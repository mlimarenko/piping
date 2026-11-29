import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Link } from "react-router";
import { AlertTriangle, Copy, Eye, Gauge, Loader2, RefreshCw } from "lucide-react";

import SurfaceCard from "@/shared/ui-shared/SurfaceCard";
import EmptyState from "@/shared/ui-shared/EmptyState";
import { TablePagination } from "@/shared/ui-shared/Pagination";
import { tablePageSizeOptions } from "@/shared/ui-shared/tableState";
import { Button } from "@/shared/ui-primitives/button";
import { useTablePageSize } from "@/shared/hooks/useTablePageSize";
import { notify } from "@/shared/lib/notifications";
import {
  getServiceDiscoveryPreview,
  serviceDiscoveryCollectorUrl,
} from "@/features/observability/api";
import { COVERAGE_REASONS } from "@/features/observability/coverage";
import { SERVICE_DISCOVERY_PREVIEW_KEY } from "@/features/observability/keys";
import { coverageExplanationsHref } from "@/features/observability/observabilityRoutes";
import SdTargetGroups from "./SdTargetGroups";

/**
 * Live preview of the Service Discovery targets Prometheus will scrape, plus
 * the collector endpoint and a ready-to-paste `http_sd_configs` snippet.
 * Read-only — it reflects whatever the exporter assignments currently produce.
 *
 * The preview is one server page of an exact fleet total: the counts below say
 * which is which, and the collector endpoint always returns the complete
 * current snapshot rather than this page.
 */
const SdPreviewPanel = () => {
  const { t } = useTranslation();
  const pageSize = useTablePageSize();
  const [previewEnabled, setPreviewEnabled] = useState(false);
  // Offset in hosts, not pages, so the request matches the server contract.
  const [offset, setOffset] = useState(0);
  const limit = pageSize.value;
  const previewQuery = useQuery({
    queryKey: [...SERVICE_DISCOVERY_PREVIEW_KEY, "page", { limit, offset }],
    queryFn: () => getServiceDiscoveryPreview({ limit, offset }),
    enabled: previewEnabled,
    retry: false,
  });

  const collectorUrl = serviceDiscoveryCollectorUrl();
  const scrapeSnippet = `- job_name: piping-discovery
  http_sd_configs:
    - url: "${collectorUrl}"
      refresh_interval: 30s`;

  const [copyState, setCopyState] = useState<"url" | "snippet" | "output" | null>(null);
  const copy = async (text: string, which: "url" | "snippet" | "output") => {
    try {
      await navigator.clipboard.writeText(text);
      setCopyState(which);
      window.setTimeout(() => setCopyState(null), 1500);
      notify("success", t("copied", { defaultValue: "Copied" }));
    } catch {
      notify("error", t("observability.workflow.copyFailed", { defaultValue: "Could not copy. Select and copy the value manually." }));
    }
  };

  const data = previewQuery.data;
  const hosts = data?.hosts ?? [];
  const groups = data?.groups ?? [];
  const pageTargets = groups.reduce((sum, group) => sum + group.targets.length, 0);
  // A failed refresh keeps the previous sample; it must not look current.
  const stale = previewQuery.isError && data !== undefined;
  // The server clamps `limit`; navigate by the size it actually applied.
  const stride = data && data.limit > 0 ? data.limit : limit;
  const page = stride > 0 ? Math.floor(offset / stride) : 0;
  const reasonEntries = data
    ? COVERAGE_REASONS.flatMap((reason) => {
        const count = data.reason_totals[reason];
        return count > 0 ? [{ reason, count }] : [];
      })
    : [];

  return (
    <SurfaceCard className="min-w-0 overflow-hidden">
      <div className="border-b border-border px-3 py-3">
        <div className="flex items-start justify-between gap-3">
          <div>
            <h2 className="text-sm font-semibold text-foreground">
              {t("observability.sd.previewTitle", { defaultValue: "Discovery preview" })}
            </h2>
            <p className="text-xs text-muted-foreground">
              {t("observability.sd.previewHint", {
                defaultValue: "One page of emitted targets, not scrape health. The collector endpoint always returns the complete snapshot.",
              })}
            </p>
          </div>
          <Button
            variant="ghost"
            size="icon-sm"
            aria-label={t("retry", { defaultValue: "Retry" })}
            disabled={!previewEnabled || previewQuery.isFetching}
            onClick={() => void previewQuery.refetch()}
          >
            <RefreshCw className={previewQuery.isFetching ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
          </Button>
        </div>
      </div>

      <div className="space-y-3 p-3">
        <div className="flex items-center justify-between gap-2">
          <span className="text-xs text-muted-foreground">
            {t("observability.collectorEndpoint", { defaultValue: "Collector endpoint" })}
          </span>
          <Button
            variant="ghost"
            size="icon-sm"
            aria-label={t("copy", { defaultValue: "Copy" })}
            onClick={() => void copy(collectorUrl, "url")}
          >
            <Copy className={copyState === "url" ? "h-3.5 w-3.5 text-status-positive" : "h-3.5 w-3.5"} />
          </Button>
        </div>
        <code className="block break-all rounded-md border border-border bg-accent p-2 text-xs text-muted-foreground">
          {collectorUrl}
        </code>

        <div className="flex items-center justify-between gap-2">
          <span className="text-xs text-muted-foreground">
            {t("observability.scrapeConfig", { defaultValue: "Scrape config" })}
          </span>
          <Button
            variant="ghost"
            size="icon-sm"
            aria-label={t("copy", { defaultValue: "Copy" })}
            onClick={() => void copy(scrapeSnippet, "snippet")}
          >
            <Copy
              className={copyState === "snippet" ? "h-3.5 w-3.5 text-status-positive" : "h-3.5 w-3.5"}
            />
          </Button>
        </div>
        <pre className="overflow-auto rounded-md border border-border bg-accent p-2 text-xs text-muted-foreground">
          {scrapeSnippet}
        </pre>

        {!previewEnabled ? (
          <div className="rounded-md border border-dashed border-border bg-background p-3 text-center">
            <Gauge className="mx-auto h-5 w-5 text-primary" />
            <p className="mt-2 text-xs font-semibold text-foreground">
              {t("observability.sd.previewDeferredTitle", {
                defaultValue: "Preview is loaded on demand",
              })}
            </p>
            <p className="mx-auto mt-1 max-w-[24rem] text-xs leading-5 text-muted-foreground">
              {t("observability.sd.previewDeferredHint", {
                defaultValue:
                  "Large inventories can emit thousands of targets. Load one page of the discovery output when you need to inspect it.",
              })}
            </p>
            <Button
              className="mt-3 gap-1.5"
              onClick={() => setPreviewEnabled(true)}
            >
              <Eye className="h-3.5 w-3.5" />
              {t("observability.sd.loadPreview", { defaultValue: "Load sample" })}
            </Button>
          </div>
        ) : previewQuery.isPending ? (
          <div className="flex items-center justify-center py-10 text-xs text-muted-foreground">
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            {t("loading", { defaultValue: "Loading…" })}
          </div>
        ) : !data ? (
          <EmptyState
            icon={AlertTriangle}
            title={t("dataTable.errorTitle", { defaultValue: "Failed to load" })}
            description={t("observability.sd.loadFailed", {
              defaultValue:
                "Could not load the discovery sample. Check that the service is reachable, then retry. A request above the discovery scan budget is refused as a whole instead of returning a partial sample.",
            })}
            actionLabel={t("retry", { defaultValue: "Retry" })}
            onAction={() => void previewQuery.refetch()}
          />
        ) : (
          <>
            {stale && (
              <div
                role="alert"
                className="flex flex-wrap items-start justify-between gap-2 rounded-md border border-status-warning/40 bg-status-warning/10 p-2"
              >
                <div className="flex min-w-0 items-start gap-2">
                  <AlertTriangle className="mt-0.5 size-4 shrink-0 text-status-warning" />
                  <div className="min-w-0">
                    <p className="text-xs font-semibold text-foreground">
                      {t("observability.sd.staleTitle", { defaultValue: "Showing the last successful sample" })}
                    </p>
                    <p className="text-xs leading-5 text-muted-foreground">
                      {t("observability.sd.staleHint", {
                        defaultValue: "The refresh failed, so these counts and targets may be out of date.",
                      })}
                    </p>
                  </div>
                </div>
                <Button
                  variant="outline"
                  size="sm"
                  disabled={previewQuery.isFetching}
                  onClick={() => void previewQuery.refetch()}
                >
                  {t("retry", { defaultValue: "Retry" })}
                </Button>
              </div>
            )}

            <div className="grid grid-cols-2 gap-2">
              {[
                {
                  label: t("observability.sd.hostsOnPage", { defaultValue: "Hosts on this page" }),
                  value: hosts.length,
                },
                {
                  label: t("observability.sd.hostsEligible", { defaultValue: "Eligible hosts" }),
                  value: data.total,
                },
                {
                  label: t("observability.sd.targetsOnPage", { defaultValue: "Targets on this page" }),
                  value: pageTargets,
                },
                {
                  label: t("observability.sd.groupsOnPage", { defaultValue: "Groups on this page" }),
                  value: groups.length,
                },
              ].map((stat) => (
                <div
                  key={stat.label}
                  className="rounded-md border border-border bg-background p-2"
                >
                  <p className="break-words text-xs uppercase text-muted-foreground">{stat.label}</p>
                  <p className="mt-1 text-lg font-semibold tabular-nums">{stat.value}</p>
                </div>
              ))}
            </div>

            <div className="space-y-1 text-xs leading-5 text-muted-foreground">
              <p>
                {data.complete
                  ? t("observability.sd.pageComplete", {
                      total: data.total,
                      defaultValue: "All {{total}} eligible hosts are on this page.",
                    })
                  : t("observability.sd.pageRange", {
                      total: data.total,
                      defaultValue: "One page of {{total}} eligible hosts. This is not the full list.",
                    })}
              </p>
              <p>
                {t("observability.sd.matchedHosts", {
                  matched: data.matched_hosts,
                  defaultValue: "{{matched}} visible hosts matched the filters.",
                })}
              </p>
              <p>
                {t("observability.sd.scanBudget", {
                  limit: data.scan_limit,
                  defaultValue: "Scan budget: {{limit}} visible matching hosts. Requests exceeding it are refused.",
                })}
              </p>
              {data.limit < limit && (
                <p>
                  {t("observability.sd.pageLimitCapped", {
                    limit: data.limit,
                    defaultValue: "The server capped this page at {{limit}} hosts.",
                  })}
                </p>
              )}
            </div>

            {reasonEntries.length > 0 && (
              <div className="rounded-md border border-border bg-background p-2">
                <p className="text-xs font-semibold text-foreground">
                  {t("observability.sd.coverageReasonsTitle", { defaultValue: "Coverage reasons" })}
                </p>
                <ul className="mt-1 grid gap-1">
                  {reasonEntries.map(({ reason, count }) => (
                    <li key={reason}>
                      <Link
                        to={coverageExplanationsHref()}
                        className="flex items-baseline justify-between gap-2 rounded-sm text-xs text-muted-foreground underline-offset-2 hover:text-foreground hover:underline focus-visible:ring-2 focus-visible:ring-ring"
                      >
                        <span className="min-w-0 flex-1">{t(`observability.monitoring.reason.${reason}`)}</span>
                        <span className="tabular-nums text-foreground">{count}</span>
                      </Link>
                    </li>
                  ))}
                </ul>
                <p className="mt-1 text-xs leading-5 text-muted-foreground">
                  {t("observability.sd.excludedHint", {
                    defaultValue: "Each reason opens monitoring coverage, where every host is listed with its state and explanation.",
                  })}
                </p>
              </div>
            )}

            <div className="max-h-[22rem] overflow-auto rounded-md border border-border">
              {data.total === 0 ? (
                <EmptyState
                  icon={Gauge}
                  title={t("observability.noTargets", { defaultValue: "No targets yet" })}
                  description={t("observability.noTargetsDescription", {
                    defaultValue: "Create an exporter assignment to start discovering targets.",
                  })}
                />
              ) : groups.length === 0 ? (
                <EmptyState
                  icon={Gauge}
                  title={t("observability.noTargets", { defaultValue: "No targets yet" })}
                  description={t("observability.sd.noPageTargetsHint", {
                    defaultValue:
                      "These hosts are eligible for monitoring, but this page renders no discovery targets. Coverage explains their scrape state.",
                  })}
                />
              ) : (
                <SdTargetGroups groups={groups} />
              )}
            </div>

            {data.total > 0 && (
              <nav aria-label={t("observability.sd.pages", { defaultValue: "Discovery preview pages" })}>
                <TablePagination
                  compact
                  page={page}
                  pageSize={stride}
                  pageSizeOptions={tablePageSizeOptions(stride)}
                  total={data.total}
                  onPageChange={(next) => setOffset(next * stride)}
                  onPageSizeChange={(next) => {
                    pageSize.setValue(next);
                    setOffset(0);
                  }}
                />
              </nav>
            )}

            <Button
              variant="outline"
              onClick={() => void copy(JSON.stringify(data, null, 2), "output")}
            >
              <Copy className="size-4" />
              {t("observability.workflow.copyOutput", { defaultValue: "Copy sample output" })}
            </Button>
          </>
        )}
      </div>
    </SurfaceCard>
  );
};

export default SdPreviewPanel;
