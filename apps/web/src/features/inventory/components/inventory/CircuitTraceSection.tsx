import { useMemo, useState } from "react";
import { Link, useLocation } from "react-router";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { AlertCircle, ArrowRight, Cable, Loader2, RefreshCw } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import type { Resource } from "@/shared/api/types";
import FormSection from "@/shared/ui-shared/FormSection";
import StatusChip from "@/shared/ui-shared/StatusChip";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import { cn } from "@/shared/lib/utils";
import {
  listResources,
  traceCablingEndpoint,
  type CablingEndpointRef,
  type CablingTrace,
  type CablingTraceState,
} from "@/features/inventory/api";
import { inventoryResourceDetailHref, isInventoryEntityKey } from "@/features/inventory/resourceLinks";

interface CircuitTraceSectionProps {
  kind: "circuit" | "circuit-termination";
  resource: Resource;
}

function traceStatusTone(state: CablingTraceState): "positive" | "warning" | "negative" | "neutral" {
  switch (state) {
    case "complete":
      return "positive";
    case "incomplete":
    case "split":
      return "warning";
    case "invalid":
    case "position-conflict":
      return "negative";
    default:
      return "neutral";
  }
}

function endpointEntityKey(kind: CablingEndpointRef["kind"]): string | null {
  switch (kind) {
    case "interface":
      return "Interfaces";
    case "front-port":
      return "Front Ports";
    case "rear-port":
      return "Rear Ports";
    case "console-port":
      return "Console Ports";
    case "console-server-port":
      return "Console Server Ports";
    case "power-port":
      return "Power Ports";
    case "power-outlet":
      return "Power Outlets";
    case "power-feed":
      return "Power Feeds";
    case "circuit-termination":
      return "Circuit Terminations";
    default:
      return null;
  }
}

function EndpointLabel({
  endpoint,
  returnTo,
  hiddenLabel,
}: {
  endpoint: CablingEndpointRef | null | undefined;
  returnTo: string;
  hiddenLabel: string;
}) {
  if (!endpoint) {
    return <span className="italic text-muted-foreground">—</span>;
  }
  if (!endpoint.label) {
    return (
      <span className="italic text-muted-foreground" data-testid="circuit-trace-hidden-segment">
        {hiddenLabel}
      </span>
    );
  }
  const entityKey = endpointEntityKey(endpoint.kind);
  const href =
    entityKey && isInventoryEntityKey(entityKey)
      ? inventoryResourceDetailHref(entityKey, endpoint.id, returnTo)
      : null;

  return href ? (
    <Link
      to={href}
      className="font-medium text-primary underline underline-offset-2 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      {endpoint.label}
    </Link>
  ) : (
    <span className="font-medium text-foreground">{endpoint.label}</span>
  );
}

function TraceSurface({
  title,
  trace,
  returnTo,
  viewMode,
}: {
  title?: string;
  trace: CablingTrace;
  returnTo: string;
  viewMode: "chain" | "list";
}) {
  const { t } = useTranslation();
  const hiddenLabel = t("inventory.circuitTrace.hiddenSegment");

  return (
    <div className="flex flex-col gap-2.5 rounded-md border border-border bg-background p-3 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          {title && <h3 className="font-semibold text-foreground">{title}</h3>}
          <StatusChip
            status={traceStatusTone(trace.state)}
            label={t(`inventory.circuitTrace.states.${trace.state}`, {
              defaultValue: trace.state,
            })}
          />
          <Badge variant="outline" className="h-6 font-mono tabular-nums">
            {t("inventory.circuitTrace.summaryHops", {
              hops: trace.summary.hop_count,
              cables: trace.summary.cable_count,
            })}
          </Badge>
        </div>
      </div>

      {trace.segments.length === 0 ? (
        <p className="text-muted-foreground">{t("inventory.circuitTrace.noSegments")}</p>
      ) : viewMode === "chain" ? (
        <ol
          aria-label={t("inventory.circuitTrace.orderedPathLabel")}
          className="flex flex-wrap items-center gap-2"
          data-testid="circuit-trace-chain"
        >
          {trace.segments.map((seg) => (
            <li
              key={`${seg.index}-${seg.from.id}`}
              className="flex flex-wrap items-center gap-1.5 rounded border border-border/70 bg-muted/20 px-2.5 py-1.5"
            >
              <span className="font-mono text-[11px] text-muted-foreground">#{seg.index + 1}</span>
              <EndpointLabel endpoint={seg.from} returnTo={returnTo} hiddenLabel={hiddenLabel} />
              <ArrowRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
              {seg.cable && (
                <span className="inline-flex items-center gap-1 rounded bg-accent/30 px-1.5 py-0.5 font-mono text-[11px]">
                  <Cable className="h-3 w-3 shrink-0" aria-hidden="true" />
                  {seg.cable.label ? (
                    <Link
                      to={inventoryResourceDetailHref("Cables", seg.cable.id, returnTo)!}
                      className="underline underline-offset-2"
                    >
                      {seg.cable.label}
                    </Link>
                  ) : (
                    <span>{hiddenLabel}</span>
                  )}
                </span>
              )}
              <ArrowRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
              {seg.to ? (
                <EndpointLabel endpoint={seg.to} returnTo={returnTo} hiddenLabel={hiddenLabel} />
              ) : (
                <span className="font-medium text-status-negative">
                  {t("inventory.circuitTrace.unresolvedEnd")}
                </span>
              )}
            </li>
          ))}
        </ol>
      ) : (
        <ol
          aria-label={t("inventory.circuitTrace.orderedPathLabel")}
          className="flex flex-col divide-y divide-border/60 rounded border border-border/70"
          data-testid="circuit-trace-list"
        >
          {trace.segments.map((seg) => (
            <li
              key={`${seg.index}-${seg.from.id}`}
              className="flex flex-wrap items-center justify-between gap-2 px-2.5 py-2"
            >
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-mono text-muted-foreground">#{seg.index + 1}</span>
                <EndpointLabel endpoint={seg.from} returnTo={returnTo} hiddenLabel={hiddenLabel} />
                <ArrowRight className="h-3.5 w-3.5 text-muted-foreground" aria-hidden="true" />
                {seg.to ? (
                  <EndpointLabel endpoint={seg.to} returnTo={returnTo} hiddenLabel={hiddenLabel} />
                ) : (
                  <span className="font-medium text-status-negative">
                    {t("inventory.circuitTrace.unresolvedEnd")}
                  </span>
                )}
              </div>
              <div className="flex flex-wrap items-center gap-2 text-muted-foreground">
                <span className="font-mono">{seg.traversal}</span>
                {seg.cable && (
                  <span>
                    {seg.cable.label ? (
                      <Link
                        to={inventoryResourceDetailHref("Cables", seg.cable.id, returnTo)!}
                        className="underline underline-offset-2"
                      >
                        {seg.cable.label}
                      </Link>
                    ) : (
                      hiddenLabel
                    )}
                  </span>
                )}
                {seg.note && <span>{seg.note}</span>}
              </div>
            </li>
          ))}
        </ol>
      )}

      {trace.issues.length > 0 && (
        <div
          role="alert"
          className="flex flex-col gap-1 rounded border border-status-negative/40 bg-status-negative/5 p-2.5 text-status-negative"
        >
          <p className="inline-flex items-center gap-1.5 font-semibold">
            <AlertCircle className="h-3.5 w-3.5 shrink-0" />
            <span>{t("inventory.circuitTrace.issuesHeading")}</span>
          </p>
          <ul className="list-disc space-y-0.5 pl-4">
            {trace.issues.map((issue, idx) => (
              <li key={`${issue.code}-${idx}`}>
                <span className="font-mono">{issue.code}</span>: {issue.message}
              </li>
            ))}
          </ul>
        </div>
      )}
    </div>
  );
}

export default function CircuitTraceSection({ kind, resource }: CircuitTraceSectionProps) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const location = useLocation();
  const [viewMode, setViewMode] = useState<"chain" | "list">("chain");

  const canRead = can("READ", "INVENTORY");
  const returnTo = `${location.pathname}${location.search}${location.hash}`;

  const terminationsQuery = useQuery({
    queryKey: ["inventory", "circuit-trace", "terminations", resource.id],
    queryFn: () => listResources("Circuit Terminations", { limit: 200, offset: 0 }),
    enabled: canRead && kind === "circuit",
  });

  const circuitTerminations = useMemo(() => {
    if (kind === "circuit-termination") {
      return [
        {
          id: resource.id,
          side: resource.termSide ?? "A",
          label: resource.name,
        },
      ];
    }
    return (terminationsQuery.data?.items ?? [])
      .filter((item) => item.circuitId === resource.id)
      .sort((a, b) => (a.termSide ?? "").localeCompare(b.termSide ?? ""))
      .map((item) => ({
        id: item.id,
        side: item.termSide ?? "?",
        label: item.name,
      }));
  }, [kind, resource.id, resource.termSide, resource.name, terminationsQuery.data]);

  const tracesQuery = useQuery({
    queryKey: [
      "inventory",
      "circuit-trace",
      kind,
      resource.id,
      circuitTerminations.map((ct) => ct.id).join(","),
    ],
    queryFn: async () => {
      const results = await Promise.all(
        circuitTerminations.map(async (ct) => ({
          ...ct,
          trace: await traceCablingEndpoint({
            kind: "circuit-termination",
            id: ct.id,
            label: ct.label,
          }),
        })),
      );
      return results;
    },
    enabled: canRead && circuitTerminations.length > 0,
  });

  if (!canRead) return null;

  const isLoading =
    (kind === "circuit" && terminationsQuery.isPending) ||
    (circuitTerminations.length > 0 && tracesQuery.isPending);
  const isError =
    (kind === "circuit" && terminationsQuery.isError) || tracesQuery.isError;

  return (
    <FormSection
      title={t("inventory.circuitTrace.section")}
      description={t("inventory.circuitTrace.description")}
      action={
        <div className="flex flex-wrap items-center gap-2">
          <div
            role="group"
            aria-label={t("inventory.circuitTrace.viewModeLabel")}
            className="inline-flex overflow-hidden rounded-md border border-border"
          >
            {(["chain", "list"] as const).map((mode) => (
              <button
                key={mode}
                type="button"
                aria-pressed={viewMode === mode}
                onClick={() => setViewMode(mode)}
                className={cn(
                  "min-h-8 px-2.5 text-xs font-medium transition-colors",
                  viewMode === mode
                    ? "bg-primary/15 text-primary"
                    : "text-muted-foreground hover:bg-accent/20 hover:text-foreground",
                )}
              >
                {mode === "chain"
                  ? t("inventory.circuitTrace.viewChain")
                  : t("inventory.circuitTrace.viewList")}
              </button>
            ))}
          </div>
          <Button
            type="button"
            size="sm"
            variant="outline"
            onClick={() => {
              if (kind === "circuit") void terminationsQuery.refetch();
              void tracesQuery.refetch();
            }}
          >
            <RefreshCw className="h-3.5 w-3.5" />
            {t("refresh")}
          </Button>
        </div>
      }
      contentClassName="flex flex-col gap-3"
    >
      {isLoading ? (
        <div className="flex items-center gap-2 py-2 text-xs text-muted-foreground" role="status">
          <Loader2 className="h-3.5 w-3.5 animate-spin" />
          <span>{t("loading")}</span>
        </div>
      ) : isError ? (
        <div
          role="alert"
          className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-status-negative/40 bg-status-negative/5 px-3 py-2 text-xs text-status-negative"
        >
          <span className="inline-flex items-center gap-1.5">
            <AlertCircle className="h-3.5 w-3.5 shrink-0" />
            {t("inventory.circuitTrace.loadError")}
          </span>
        </div>
      ) : circuitTerminations.length === 0 ? (
        <p className="text-xs text-muted-foreground">{t("inventory.circuitTrace.noTerminations")}</p>
      ) : (
        (tracesQuery.data ?? []).map((entry) => (
          <TraceSurface
            key={entry.id}
            title={
              kind === "circuit"
                ? t("inventory.circuitTrace.sideTitle", { side: entry.side })
                : undefined
            }
            trace={entry.trace}
            returnTo={returnTo}
            viewMode={viewMode}
          />
        ))
      )}
    </FormSection>
  );
}
