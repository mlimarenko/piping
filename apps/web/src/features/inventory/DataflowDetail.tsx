import { useTranslation } from "react-i18next";
import { Link, useLocation } from "react-router";
import { useQuery } from "@tanstack/react-query";
import { useRef, useState, type ReactNode } from "react";
import { X } from "lucide-react";
import { Button } from "@/shared/ui-primitives/button";
import InspectorPane from "@/shared/ui-shared/InspectorPane";
import { useIsMobile } from "@/shared/hooks/use-mobile";
import type { Dataflow, DataflowEndpointResponse } from "./dataflows-api";
import { FlowStatus, FlowTraffic } from "./DataflowConnection";
import DataflowEndpointMembers from "./DataflowEndpointMembers";
import { dataflowEndpointInput, dataflowEndpointKey, endpointDisplayName, endpointTypeLabel } from "./dataflowEndpoints";
import { listApplications, listDataflowGroups } from "./dataflowCatalog-api";
import { inventoryResourceOptionsQuery } from "./resourceOptions";

function lookupName(items: readonly { id: string; name: string }[] | undefined, id: string | null | undefined, pending: boolean, unresolved: string, loading: string): string | null {
  if (!id) return null;
  if (pending) return loading;
  return items?.find(item => item.id === id)?.name ?? unresolved;
}

function TagList({ ids, label, tags, pending }: Readonly<{
  ids: readonly string[];
  label: string;
  tags: ReadonlyMap<string, string>;
  pending: boolean;
}>) {
  const { t } = useTranslation();
  return <section className="flex min-w-0 flex-col gap-1">
    <h3 className="text-sm font-semibold">{label}</h3>
    {ids.length > 0 ? <ul className="flex flex-wrap gap-1.5" aria-label={label}>
      {ids.map(id => <li key={id} className="surface-inset rounded-md px-2 py-0.5 text-xs">{tags.get(id) ?? (pending ? t("loading") : t("dataflows.unresolved"))}</li>)}
    </ul> : <p className="text-xs text-muted-foreground">{t("dataflows.noTags")}</p>}
  </section>;
}

function EndpointResolution({ endpoint }: Readonly<{ endpoint: DataflowEndpointResponse }>) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const name = endpointDisplayName(endpoint, t);
  return <div className="min-w-0">
    <h3 className="break-words text-sm font-medium">{name}</h3>
    <span className="text-xs text-muted-foreground">{endpointTypeLabel(endpoint, t)}</span>
    <details className="mt-1 text-sm" onToggle={event => setOpen(event.currentTarget.open)}>
      <summary aria-label={t("dataflows.resolveEndpoint", { name })} className="cursor-pointer rounded-sm py-1 text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">{t("dataflows.membersAndAddresses")}</summary>
      {open && <div className="pt-2"><DataflowEndpointMembers value={dataflowEndpointInput(endpoint)} label={name} showLabel={false} /></div>}
    </details>
  </div>;
}

function EndpointSide({ label, endpoints, flowId }: Readonly<{ label: string; endpoints: DataflowEndpointResponse[]; flowId: string }>) {
  const { t } = useTranslation();
  return <section aria-label={label} className="flex min-w-0 flex-col gap-2 border-t border-border pt-4">
    <h2 className="text-sm font-semibold">{label}</h2>
    {endpoints.length > 0 ? endpoints.map(endpoint => <EndpointResolution key={`${flowId}:${dataflowEndpointKey(endpoint)}`} endpoint={endpoint} />)
      : <p className="text-sm text-muted-foreground">{t("dataflows.endpointRequired")}</p>}
  </section>;
}

export default function DataflowDetail({ flow, onClose, onCloseAutoFocus, renderActions, writeFailed, stacked = false, outsideFilter = false }: Readonly<{
  flow?: Dataflow; onClose: () => void; onCloseAutoFocus: (event: Event) => void; renderActions?: (flow: Dataflow) => ReactNode; writeFailed: boolean;
  stacked?: boolean;
  outsideFilter?: boolean;
}>) {
  const { t } = useTranslation();
  const mobile = useIsMobile();
  const [width, setWidth] = useState(360);
  const title = useRef<HTMLHeadingElement>(null);
  const location = useLocation();
  const applications = useQuery({ queryKey: ["inventory", "applications", "list"], queryFn: () => listApplications(), enabled: !!flow?.application_id });
  const groups = useQuery({
    queryKey: ["inventory", "dataflow-groups", "list"],
    queryFn: () => listDataflowGroups(),
    enabled: !!flow && (!!flow.group_id || !!flow.blocked_by_group_id),
  });
  const tags = useQuery({ ...inventoryResourceOptionsQuery("Tags"), enabled: !!flow && (flow.tags.length > 0 || flow.inherited_tags.length > 0) });
  const tagNames = new Map((tags.data?.items ?? []).map(item => [item.id, item.name]));
  const applicationName = lookupName(applications.data, flow?.application_id, applications.isPending, t("dataflows.unresolved"), t("loading"));
  const groupName = lookupName(groups.data, flow?.group_id, groups.isPending, t("dataflows.unresolved"), t("loading"));
  const blockedGroupName = lookupName(groups.data, flow?.blocked_by_group_id, groups.isPending, t("dataflows.unresolved"), t("loading"));
  const policySearch = new URLSearchParams(location.search);
  policySearch.delete("flow");
  policySearch.set("policy", "1");
  if (!flow) return null;
  return <InspectorPane width={width} onResize={setWidth} overlay={false} mobile={mobile} stacked={stacked}
    title={flow.name} outsideFilter={outsideFilter} onClose={onClose}
    onOpenAutoFocus={event => { event.preventDefault(); title.current?.focus(); }} onCloseAutoFocus={onCloseAutoFocus}>
      <header className="flex items-start justify-between gap-3 border-b border-border p-4">
        <div className="min-w-0">
          <h2 ref={title} tabIndex={-1} className="break-words text-base font-semibold">{flow.name}</h2>
          <div className="mt-2"><FlowTraffic flow={flow} /></div>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          {renderActions?.(flow)}
          <Button variant="ghost" size="icon" aria-label={t("close")} onClick={onClose}><X className="size-4" aria-hidden="true" /></Button>
        </div>
      </header>
      <div className="flex min-h-0 flex-col gap-5 overflow-y-auto p-4 text-foreground">
        {writeFailed && <p role="alert" className="text-sm text-destructive">{t("dataflows.writeFailed")}</p>}
        <dl className="grid min-w-0 gap-2 text-sm">
          <div className="flex min-w-0 flex-wrap items-baseline justify-between gap-2">
            <dt className="text-muted-foreground">{t("dataflows.effectiveStatus")}</dt>
            <dd><FlowStatus flow={flow} /></dd>
          </div>
          {applicationName && <div className="flex min-w-0 flex-wrap items-baseline justify-between gap-2">
            <dt className="text-muted-foreground">{t("dataflows.bulkApplication")}</dt>
            <dd className="min-w-0 break-words text-right">{applicationName}</dd>
          </div>}
          {groupName && <div className="flex min-w-0 flex-wrap items-baseline justify-between gap-2">
            <dt className="text-muted-foreground">{t("dataflows.bulkGroup")}</dt>
            <dd className="min-w-0 break-words text-right">{groupName}</dd>
          </div>}
        </dl>
        {blockedGroupName && <p role="status" className="rounded-md border border-border p-3 text-sm">{t("dataflows.blockedByGroup", { name: blockedGroupName })}</p>}
        <EndpointSide label={t("dataflows.sources")} endpoints={flow.sources} flowId={flow.id} />
        <EndpointSide label={t("dataflows.destinations")} endpoints={flow.destinations} flowId={flow.id} />
        {(flow.tags.length > 0 || flow.inherited_tags.length > 0) && <div className="grid min-w-0 gap-4 border-t border-border pt-4">
          {flow.tags.length > 0 && <TagList label={t("dataflows.directTags")} ids={flow.tags} tags={tagNames} pending={tags.isPending} />}
          {flow.inherited_tags.length > 0 && <TagList label={t("dataflows.inheritedTags")} ids={flow.inherited_tags} tags={tagNames} pending={tags.isPending} />}
        </div>}
        {flow.comments && <section className="flex flex-col gap-1 border-t border-border pt-4">
          <h3 className="text-sm font-semibold">{t("dataflows.comments", { defaultValue: "Comments" })}</h3>
          <p className="whitespace-pre-wrap break-words text-sm text-muted-foreground">{flow.comments}</p>
        </section>}
        {flow.description && <details className="border-t border-border pt-4"><summary className="cursor-pointer rounded-sm text-sm font-medium focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">{t("dataflows.evidence")}</summary><p className="mt-4 whitespace-pre-wrap break-words text-sm text-muted-foreground">{flow.description}</p></details>}
        <Link className="w-fit rounded-sm text-sm font-medium text-primary underline-offset-4 hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring" to={{ pathname: "/inventory/dataflows", search: `?${policySearch}`, hash: location.hash }} onClick={onClose}>{t("dataflows.policyTitle")}</Link>
        <p className="text-xs text-muted-foreground">{t("dataflows.detailHint")}</p>
      </div>
  </InspectorPane>;
}
