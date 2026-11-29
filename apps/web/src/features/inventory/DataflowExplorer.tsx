import { useCallback, useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { useLocation, useNavigate, useSearchParams } from "react-router";
import { ChevronLeft, ChevronRight } from "lucide-react";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import PageState from "@/shared/ui-shared/PageState";
import SurfaceCard from "@/shared/ui-shared/SurfaceCard";
import type { Dataflow } from "./dataflows-api";
import DataflowDrilldown from "./DataflowDrilldown";
import DataflowTopology from "./DataflowTopology";
import { dataflowEndpointKey, endpointDisplayName, endpointTypeLabel } from "./dataflowEndpoints";
import { buildDataflowGraph, dataflowObjectKey, dataflowRelations } from "./dataflowVisualization";

const NODE_PARAM = "node";
const SEARCH_LIMIT = 8;

export type DataflowExplorerContext = {
  focus: string | null;
  page: number | null;
  settled: boolean;
  focusUnavailable: boolean;
};

export type DataflowExplorerContextChange = (
  changes: { focus?: string | null; page?: number | null },
  options?: { replace?: boolean; focusUnavailable?: boolean },
) => void;

/**
 * Readable object neighbourhood explorer. The page keeps its list view and the
 * single shared inspector; this component owns only the graph and its focus.
 */
export default function DataflowExplorer({ flows, loading, failed, onRetry, topologyContext, onTopologyContextChange, selected, onSelect }: Readonly<{
  flows: Dataflow[];
  loading: boolean;
  failed: boolean;
  onRetry: () => void;
  topologyContext?: DataflowExplorerContext;
  onTopologyContextChange?: DataflowExplorerContextChange;
  selected?: Dataflow;
  onSelect: (flow: Dataflow, opener: HTMLElement) => void;
}>) {
  const { t } = useTranslation();
  const [params] = useSearchParams();
  const location = useLocation();
  const navigate = useNavigate();
  const graph = useMemo(() => buildDataflowGraph(flows), [flows]);
  const [search, setSearch] = useState("");
  const [page, setPage] = useState(0);
  const [edgeKey, setEdgeKey] = useState<string | null>(null);
  const nodeParam = params.get(NODE_PARAM) || null;
  const selectedEndpoint = selected?.sources[0] ?? selected?.destinations[0];
  const selectedKey = selectedEndpoint ? dataflowObjectKey(selectedEndpoint) : null;
  const knownSelectedKey = selectedKey && graph.nodes.some(node => node.key === selectedKey) ? selectedKey : null;
  const requestedFocus = topologyContext ? (topologyContext.focus ?? knownSelectedKey) : (nodeParam ?? knownSelectedKey);
  const resolvedFocus = useMemo(() => {
    if (!requestedFocus) return null;
    if (graph.nodes.some(node => node.key === requestedFocus)) return requestedFocus;
    const matchedEndpoint = flows.flatMap(flow => [...flow.sources, ...flow.destinations])
      .find(endpoint => dataflowEndpointKey(endpoint) === requestedFocus);
    return matchedEndpoint ? dataflowObjectKey(matchedEndpoint) : requestedFocus;
  }, [flows, graph.nodes, requestedFocus]);
  const activePage = topologyContext ? (topologyContext.page !== null ? topologyContext.page - 1 : 0) : page;
  const relations = useMemo(() => dataflowRelations(graph, resolvedFocus, activePage), [activePage, graph, resolvedFocus]);

  useEffect(() => {
    if (!topologyContext?.settled || !onTopologyContextChange) return;
    if (topologyContext.focus && !graph.nodes.some(node => node.key === resolvedFocus)) {
      onTopologyContextChange({ focus: null, page: null }, { replace: true, focusUnavailable: graph.nodes.length > 0 });
      return;
    }
    if (topologyContext.page !== null && relations.pages > 0 && topologyContext.page > relations.pages) {
      onTopologyContextChange({ page: relations.pages === 1 ? null : relations.pages }, { replace: true });
    }
  }, [graph.nodes, onTopologyContextChange, relations.pages, resolvedFocus, topologyContext]);
  const nameOf = useCallback((key: string) => {
    const node = graph.nodes.find(item => item.key === key);
    return node ? endpointDisplayName(node.endpoint, t) : t("dataflows.unresolved");
  }, [graph.nodes, t]);
  const matches = useMemo(() => {
    const query = search.trim().toLocaleLowerCase();
    if (!query) return [];
    return graph.nodes.filter(node => [
      endpointDisplayName(node.endpoint, t),
      endpointTypeLabel(node.endpoint, t),
      node.endpoint.object_id ?? "",
    ].join(" ").toLocaleLowerCase().includes(query));
  }, [graph.nodes, search, t]);
  const visibleMatches = matches.slice(0, SEARCH_LIMIT);
  const searchLabel = t("dataflows.explorerFindObject", { defaultValue: "Find object" });
  const visibleEdge = edgeKey ? relations.visibleEdges.find(edge => edge.key === edgeKey) : undefined;
  const drilldownFlows = visibleEdge?.flows ?? relations.incidentFlows;
  const scope = visibleEdge
    ? `${nameOf(visibleEdge.source)} → ${nameOf(visibleEdge.destination)}`
    : relations.center ? nameOf(relations.center.key) : "";

  const changeNode = (key: string) => {
    setEdgeKey(null);
    setSearch("");
    if (onTopologyContextChange) {
      onTopologyContextChange({ focus: key, page: null });
      return;
    }
    setPage(0);
    const next = new URLSearchParams(params);
    next.set(NODE_PARAM, key);
    void navigate({ pathname: location.pathname, search: `?${next.toString()}`, hash: location.hash });
  };

  const changePage = (next: number) => {
    setEdgeKey(null);
    if (onTopologyContextChange) {
      onTopologyContextChange({ page: next === 0 ? null : next + 1 });
      return;
    }
    setPage(next);
  };

  if (loading) return <SurfaceCard><PageState kind="loading" title={t("dataflows.overviewLoading")} /></SurfaceCard>;
  if (failed) return <SurfaceCard><PageState kind="error" title={t("dataflows.loadFailed")} action={<Button variant="outline" onClick={onRetry}>{t("retry")}</Button>} /></SurfaceCard>;
  if (!flows.length) return <SurfaceCard><PageState kind="empty" title={t("dataflows.empty")} /></SurfaceCard>;

  return <SurfaceCard role="region" aria-label={t("dataflows.topologyTitle")} className="overflow-hidden">
    <div className="flex flex-col gap-2 border-b border-border p-3">
      <div className="flex flex-wrap items-center gap-2">
        <Input
          className="min-w-0 flex-1 basis-56 sm:w-64 sm:flex-none"
          aria-label={searchLabel}
          placeholder={searchLabel}
          value={search}
          onChange={event => setSearch(event.target.value)}
        />
        <output className="text-xs text-muted-foreground">{t("dataflows.neighborhoodCountsCompact", {
          shown: relations.shownNeighbors,
          total: relations.neighbors,
          count: relations.incidentFlows.length,
        })}</output>
        {relations.pages > 1 && <div className="ml-auto flex items-center gap-1">
          <Button variant="outline" size="icon-sm" aria-label={t("dataflows.previousNeighbors")} disabled={relations.page === 0} onClick={() => changePage(relations.page - 1)}>
            <ChevronLeft aria-hidden="true" className="size-4" />
          </Button>
          <span className="whitespace-nowrap text-xs tabular-nums">{relations.page + 1} / {relations.pages}</span>
          <Button variant="outline" size="icon-sm" aria-label={t("dataflows.nextNeighbors")} disabled={relations.page >= relations.pages - 1} onClick={() => changePage(relations.page + 1)}>
            <ChevronRight aria-hidden="true" className="size-4" />
          </Button>
        </div>}
      </div>
      {topologyContext?.focusUnavailable && relations.center && <p role="status" className="text-xs text-muted-foreground">{t("dataflows.focusUnavailable")}</p>}
      {search.trim() && <div className="flex flex-col gap-1">
        {visibleMatches.length > 0 ? <ul aria-label={searchLabel} className="flex max-h-48 flex-wrap gap-1 overflow-auto">
          {visibleMatches.map(node => <li key={node.key} className="max-w-full">
            <Button variant="outline" size="sm" className="h-auto min-h-8 max-w-full whitespace-normal py-1 text-left" onClick={() => changeNode(node.key)}>
              <span className="min-w-0 break-words [overflow-wrap:anywhere]">{endpointDisplayName(node.endpoint, t)} · {endpointTypeLabel(node.endpoint, t)}</span>
            </Button>
          </li>)}
        </ul> : <p className="text-xs text-muted-foreground">{t("dataflows.empty")}</p>}
        {matches.length > SEARCH_LIMIT && <p className="text-xs text-muted-foreground">{t("dataflows.topologySearchMore", { shown: visibleMatches.length, total: matches.length })}</p>}
      </div>}
    </div>
    <DataflowTopology
      graph={graph}
      relations={relations}
      selectedEdgeKey={edgeKey}
      selectedFlowId={selected?.id}
      onFocus={changeNode}
      onEdgeSelect={key => setEdgeKey(current => current === key ? null : key)}
    />
    <DataflowDrilldown
      key={visibleEdge?.key ?? relations.center?.key ?? "all"}
      flows={drilldownFlows}
      scope={scope}
      selectedId={selected?.id}
      onInspect={onSelect}
    />
  </SurfaceCard>;
}
