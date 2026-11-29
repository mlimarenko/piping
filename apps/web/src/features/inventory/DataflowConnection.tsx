import type { SVGProps } from "react";
import { useTranslation } from "react-i18next";
import { Globe, Layers, Network, Server, Users } from "lucide-react";
import { badgeVariants } from "@/shared/ui-primitives/badge";
import { cn } from "@/shared/lib/utils";
import { Hint } from "@/shared/ui-shared/Hint";
import type { Dataflow, DataflowEndpointResponse } from "./dataflows-api";
import { DATAFLOW_ENDPOINTS, endpointDisplayName, endpointSummaryText, endpointTypeLabel } from "./dataflowEndpoints";
import { aggregateFlowStatuses, FLOW_STATUSES, transportLabel } from "./dataflowVisualization";

const ENDPOINT_ICONS = { internet: Globe, all: Network, group: Users, host: Server, service: Layers, address: Layers, range: Layers, tag: Layers, addressgroup: Layers };
const STATUS_STYLES = {
  active: { badge: "status-active", line: "text-status-positive", dash: undefined },
  draft: { badge: "status-planned", line: "text-status-info", dash: "2 4" },
  disabled: { badge: "status-neutral", line: "text-muted-foreground", dash: "7 5" },
} as const;
const MIXED_LINE = { line: "text-muted-foreground", dash: "7 3 2 3" } as const;

export function FlowStatus({ flow, title }: Readonly<{ flow: Dataflow; title?: string }>) {
  const { t } = useTranslation();
  const badge = <span tabIndex={title ? 0 : undefined} className={cn(badgeVariants({ variant: STATUS_STYLES[flow.effective_status].badge }), "w-fit self-center bg-card")}>{t(`dataflows.statuses.${flow.effective_status}`)}</span>;
  return title ? <Hint passive content={title}>{badge}</Hint> : badge;
}

export function FlowStatusLine({ status, className, ...props }: Readonly<SVGProps<SVGPathElement> & { status: Dataflow["effective_status"] | "mixed" }>) {
  const style = status === "mixed" ? MIXED_LINE : STATUS_STYLES[status];
  return <path {...props} fill="none" stroke="currentColor" strokeDasharray={style.dash} className={cn(style.line, className)} />;
}

/**
 * The same status encoding as a graph line, for legends and bucket controls.
 * The viewBox matches the rendered 24x6 box so dashes stay at their drawn
 * length; a taller viewBox scaled down turns them into dots. `lineClassName`
 * overrides the colour where the swatch sits on a filled surface and the status
 * colours would not reach 3:1; the dash pattern still carries the status.
 */
export function FlowStatusSwatch({ status, className, lineClassName }: Readonly<{ status: Dataflow["effective_status"] | "mixed"; className?: string; lineClassName?: string }>) {
  return <svg aria-hidden="true" focusable="false" viewBox="0 0 24 6" className={cn("h-1.5 w-6 shrink-0", className)}><FlowStatusLine status={status} className={lineClassName} d="M 0 3 H 24" strokeWidth={2} /></svg>;
}

export function FlowStatusSummary({ flows }: Readonly<{ flows: Dataflow[] }>) {
  const { t } = useTranslation();
  const { counts } = aggregateFlowStatuses(flows);
  return <dl aria-label={t("dataflows.status")} className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
    {FLOW_STATUSES.map(status => <div key={status} className="inline-flex items-center gap-1.5">
      <dt className="inline-flex items-center gap-1.5">
        <FlowStatusSwatch status={status} />
        {t(`dataflows.statuses.${status}`)}
      </dt>
      <dd className="font-medium tabular-nums text-foreground">{counts[status]}</dd>
    </div>)}
    <div className="inline-flex items-center gap-1.5"><dt className="inline-flex items-center gap-1.5">
      <FlowStatusSwatch status="mixed" />
      {t("dataflows.mixedStatuses")}
    </dt><dd aria-hidden="true" /></div>
  </dl>;
}
function compactList(values: readonly number[], compact: boolean) {
  if (compact && values.length > 3) return null;
  return values.join(", ");
}

export function FlowTraffic({ flow, compact = false }: Readonly<{ flow: Dataflow; compact?: boolean }>) {
  const { t } = useTranslation();
  const icmp = flow.transport === "icmp" || flow.transport === "icmpv6";
  const destinationPorts = flow.destination_ports ?? [];
  const sourcePorts = flow.source_ports ?? [];
  const icmpTypes = flow.icmp_types ?? [];
  return <span className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-1 text-sm">
    <span className="font-semibold text-foreground">{transportLabel(flow.transport, t)}</span>
    {icmp ? icmpTypes.length > 0 && <span className="break-words font-mono text-xs text-muted-foreground">
      {t("dataflows.icmpTypes")}: {compactList(icmpTypes, compact) ?? t("dataflows.portCount", { count: icmpTypes.length })}
    </span> : <>
      <span className="break-words font-mono text-xs text-muted-foreground">{destinationPorts.length > 0 ? compactList(destinationPorts, compact) ?? t("dataflows.portCount", { count: destinationPorts.length }) : t("dataflows.anyPorts")}</span>
      {sourcePorts.length > 0 && <span className="break-words font-mono text-xs text-muted-foreground">
        {t("dataflows.sourcePorts")}: {compactList(sourcePorts, compact) ?? t("dataflows.portCount", { count: sourcePorts.length })}
      </span>}
    </>}
  </span>;
}

export function FlowTrafficSummary({ flows }: Readonly<{ flows: readonly Dataflow[] }>) {
  const { t } = useTranslation();
  const numbers = (values: readonly number[] | null | undefined) => [...new Set(values ?? [])].sort((a, b) => a - b);
  const variants = [...new Map(flows.map(flow => [
    JSON.stringify([flow.transport, numbers(flow.destination_ports), numbers(flow.source_ports), numbers(flow.icmp_types)]),
    flow,
  ])).values()];
  return <span className="flex min-w-0 flex-col gap-1">
    {variants.slice(0, 2).map(flow => <FlowTraffic key={flow.id} flow={flow} compact />)}
    {variants.length > 2 && <span className="text-xs text-muted-foreground">{t("dataflows.moreTraffic", { count: variants.length - 2 })}</span>}
  </span>;
}

/** First readable endpoint plus a bounded remainder; the full list lives in detail. */
export function EndpointSummary({ endpoints }: Readonly<{ endpoints: readonly DataflowEndpointResponse[] }>) {
  const { t } = useTranslation();
  const names = endpoints.map(endpoint => endpointDisplayName(endpoint, t));
  const summary = <span tabIndex={names.length > 1 ? 0 : undefined} className="min-w-0 break-words text-sm">{endpointSummaryText(endpoints, t)}</span>;
  return names.length > 1 ? <Hint passive content={names.join(", ")}>{summary}</Hint> : summary;
}

export function EndpointLabel({ endpoint, side }: Readonly<{ endpoint: DataflowEndpointResponse; side: string }>) {
  const { t } = useTranslation();
  const kind = DATAFLOW_ENDPOINTS[endpoint.object_type].kind;
  const Icon = ENDPOINT_ICONS[kind];
  const type = endpointTypeLabel(endpoint, t);
  const label = kind === "internet" || kind === "all" ? type : endpointDisplayName(endpoint, t);
  return <span className="flex min-w-0 items-start gap-2 text-foreground">
    <Icon aria-hidden="true" className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
    <span className="sr-only">{side} · {type}</span>
    <span className="min-w-0 text-sm font-medium [overflow-wrap:anywhere]">{label}</span>
  </span>;
}
