import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { cn } from "@/shared/lib/utils";
import type { Dataflow } from "./dataflows-api";
import { FlowStatus, FlowTraffic } from "./DataflowConnection";
import { endpointSummaryText } from "./dataflowEndpoints";

const PAGE_SIZE = 8;

/** Compact, paged flow list for the selected object or directed edge. */
export default function DataflowDrilldown({ flows, scope, selectedId, onInspect }: Readonly<{
  flows: Dataflow[];
  scope?: string;
  selectedId?: string;
  onInspect: (flow: Dataflow, opener: HTMLElement) => void;
}>) {
  const { t } = useTranslation();
  const [search, setSearch] = useState("");
  const [page, setPage] = useState(0);
  const searchable = (flow: Dataflow) => [
    flow.id,
    flow.name,
    ...flow.sources.flatMap(endpoint => [endpoint.label, endpoint.object_id]),
    ...flow.destinations.flatMap(endpoint => [endpoint.label, endpoint.object_id]),
    flow.transport,
    flow.effective_status,
    t(`dataflows.statuses.${flow.effective_status}`),
    flow.destination_ports?.join(" "),
    flow.source_ports?.join(" "),
    flow.icmp_types?.join(" "),
  ].filter(Boolean).join(" ").toLocaleLowerCase();
  const query = search.trim().toLocaleLowerCase();
  const matches = flows.filter(flow => searchable(flow).includes(query));
  const pages = Math.max(1, Math.ceil(matches.length / PAGE_SIZE));
  const current = Math.min(page, pages - 1);
  const visible = matches.slice(current * PAGE_SIZE, (current + 1) * PAGE_SIZE);
  return <section aria-label={t("dataflows.bucketTitle")} className="flex min-w-0 flex-col gap-2 border-t border-border p-3">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <h2 className="min-w-0 text-sm font-medium">{scope ? t("dataflows.inspectObject", { name: scope }) : t("dataflows.bucketTitle")}</h2>
      <output className="text-xs text-muted-foreground">{t("dataflows.bucketCount", { count: matches.length, total: flows.length })}</output>
    </div>
    <Input aria-label={t("dataflows.bucketSearch")} placeholder={t("dataflows.bucketSearch")} value={search} onChange={event => { setSearch(event.target.value); setPage(0); }} />
    {visible.length > 0 ? <ul className="flex max-h-80 flex-col divide-y divide-border overflow-y-auto">
      {visible.map(flow => <li key={flow.id}>
        <button
          type="button"
          aria-label={t("dataflows.inspectFlow", { name: flow.name })}
          aria-current={selectedId === flow.id ? "true" : undefined}
          onClick={event => onInspect(flow, event.currentTarget)}
          className={cn(
            "flex w-full min-w-0 flex-col gap-1 rounded-sm px-1.5 py-2 text-left hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
            selectedId === flow.id && "bg-accent selection-ring",
          )}
        >
          <span className="flex min-w-0 items-start justify-between gap-2">
            <span className="text-sm font-medium [overflow-wrap:anywhere]">{flow.name}</span>
            <FlowStatus flow={flow} />
          </span>
          <span className="text-[13px] text-muted-foreground [overflow-wrap:anywhere]">{endpointSummaryText(flow.sources, t)} → {endpointSummaryText(flow.destinations, t)}</span>
          <FlowTraffic flow={flow} compact />
        </button>
      </li>)}
    </ul> : <p className="text-xs text-muted-foreground">{t("dataflows.empty")}</p>}
    {matches.length > PAGE_SIZE && <div className="flex items-center justify-between gap-2">
      <Button size="sm" variant="outline" disabled={current === 0} onClick={() => setPage(current - 1)}>{t("dataflows.previousBucket")}</Button>
      <span className="text-xs tabular-nums">{current + 1} / {pages}</span>
      <Button size="sm" variant="outline" disabled={current >= pages - 1} onClick={() => setPage(current + 1)}>{t("dataflows.nextBucket")}</Button>
    </div>}
  </section>;
}
