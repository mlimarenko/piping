import { useCallback, useMemo, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { AlertTriangle, Cable, Layers, List, Network, RefreshCw, Tag } from "lucide-react";
import { Button } from "@/shared/ui-primitives/button";
import { Badge } from "@/shared/ui-primitives/badge";
import type { Resource } from "@/shared/api/types";
import {
  listCablingEndpoints,
  traceCablingEndpoint,
  type CablingTrace,
} from "../../api";
import { inventoryResourceDetailHref } from "@/features/inventory/resourceLinks";
import {
  PHYSICAL_TOPOLOGY_MAX_ENDPOINTS,
  PHYSICAL_TOPOLOGY_MAX_TRACED_ENDPOINTS,
  SUPPORTED_PHYSICAL_LAYERS,
  applyPhysicalTopologyViewParams,
  buildPhysicalNeighborhood,
  edgePath,
  endpointKindToEntity,
  filterPhysicalTopologyByLayers,
  layoutPhysicalTopology,
  nodeGroupLabel,
  parsePhysicalTopologyViewParams,
  type PhysicalTopologyEdge,
  type PhysicalTopologyGrouping,
  type PhysicalTopologyLayer,
  type PhysicalTopologyViewMode,
  type PhysicalTopologyViewState,
} from "./physicalTopology";

interface PhysicalTopologySectionProps {
  resource: Resource;
}

function edgeStrokeDasharray(edge: PhysicalTopologyEdge): string | undefined {
  if (edge.layer === "circuit") return "6 4";
  if (edge.layer === "power") return "2 4";
  return undefined;
}

function EdgeDetailLinks({ edge }: Readonly<{ edge: PhysicalTopologyEdge }>) {
  const { t } = useTranslation();
  const cableHref = edge.cable
    ? inventoryResourceDetailHref("Cables", edge.cable.id)
    : null;
  const sourceEntity = endpointKindToEntity(edge.sourceEndpoint.kind);
  const sourceHref = sourceEntity
    ? inventoryResourceDetailHref(sourceEntity, edge.sourceEndpoint.id)
    : null;
  const targetEntity = edge.targetEndpoint
    ? endpointKindToEntity(edge.targetEndpoint.kind)
    : undefined;
  const targetHref =
    edge.targetEndpoint && targetEntity
      ? inventoryResourceDetailHref(targetEntity, edge.targetEndpoint.id)
      : null;

  return (
    <div className="flex flex-wrap items-center gap-2 text-xs">
      {cableHref && (
        <Link
          to={cableHref}
          className="text-primary underline-offset-2 hover:underline"
        >
          {t("inventory.physicalTopology.openCable")}
        </Link>
      )}
      {sourceHref && (
        <Link
          to={sourceHref}
          className="text-primary underline-offset-2 hover:underline"
        >
          {t("inventory.physicalTopology.openSourceTermination")}
        </Link>
      )}
      {targetHref && (
        <Link
          to={targetHref}
          className="text-primary underline-offset-2 hover:underline"
        >
          {t("inventory.physicalTopology.openTargetTermination")}
        </Link>
      )}
    </div>
  );
}

export default function PhysicalTopologySection({
  resource,
}: Readonly<PhysicalTopologySectionProps>) {
  const { t } = useTranslation();
  const [searchParams, setSearchParams] = useSearchParams();
  const viewState = useMemo(
    () => parsePhysicalTopologyViewParams(searchParams),
    [searchParams],
  );
  const [selectedEdgeId, setSelectedEdgeId] = useState<string | null>(null);
  const [focusedNodeId, setFocusedNodeId] = useState<string | null>(null);

  const updateView = useCallback(
    (patch: Partial<PhysicalTopologyViewState>) => {
      setSearchParams(
        (prev) =>
          applyPhysicalTopologyViewParams(prev, {
            ...parsePhysicalTopologyViewParams(prev),
            ...patch,
          }),
        { replace: true },
      );
    },
    [setSearchParams],
  );

  const toggleLayer = useCallback(
    (layer: PhysicalTopologyLayer) => {
      const exists = viewState.layers.includes(layer);
      const nextLayers = exists
        ? viewState.layers.filter((l) => l !== layer)
        : [...viewState.layers, layer];
      updateView({ layers: nextLayers });
    },
    [updateView, viewState.layers],
  );

  const query = useQuery({
    queryKey: ["inventory", "physical-topology", resource.id, viewState.maxHops],
    queryFn: async () => {
      const page = await listCablingEndpoints({
        device_id: [resource.id],
        limit: PHYSICAL_TOPOLOGY_MAX_ENDPOINTS,
      });
      const cabled = page.items.filter(
        (item) => item.link_state === "cabled" || item.cable != null,
      );
      const toTrace = cabled.slice(0, PHYSICAL_TOPOLOGY_MAX_TRACED_ENDPOINTS);
      const settled = await Promise.allSettled(
        toTrace.map(async (item) => {
          const trace = await traceCablingEndpoint(item.endpoint, viewState.maxHops);
          return [item.endpoint.id, trace] as const;
        }),
      );
      const tracesByEndpointId = new Map<string, CablingTrace>();
      for (const result of settled) {
        if (result.status === "fulfilled") {
          tracesByEndpointId.set(result.value[0], result.value[1]);
        }
      }
      return buildPhysicalNeighborhood({
        rootDevice: {
          id: resource.id,
          name: resource.name || resource.id,
          site: resource.site ?? null,
          location: resource.parentName ?? null,
          rack: resource.rackName ?? null,
        },
        endpoints: page.items,
        totalEndpoints: page.total,
        tracesByEndpointId,
        maxEndpoints: PHYSICAL_TOPOLOGY_MAX_ENDPOINTS,
        maxTracedEndpoints: PHYSICAL_TOPOLOGY_MAX_TRACED_ENDPOINTS,
        maxHops: viewState.maxHops,
      });
    },
  });

  const graph = query.data;

  const layerCounts = useMemo(() => {
    const counts: Record<PhysicalTopologyLayer, number> = {
      cable: 0,
      circuit: 0,
      power: 0,
    };
    if (!graph) return counts;
    for (const edge of graph.edges) {
      counts[edge.layer] += 1;
    }
    return counts;
  }, [graph]);

  const filtered = useMemo(() => {
    if (!graph) return null;
    return filterPhysicalTopologyByLayers(graph, viewState.layers);
  }, [graph, viewState.layers]);

  const layout = useMemo(() => {
    if (!filtered) return null;
    return layoutPhysicalTopology(
      filtered.nodes,
      viewState.grouping,
      t("inventory.physicalTopology.ungrouped"),
    );
  }, [filtered, viewState.grouping, t]);

  const nodesById = useMemo(
    () => new Map((filtered?.nodes ?? []).map((n) => [n.id, n])),
    [filtered],
  );

  const selectedEdge = useMemo(
    () => filtered?.edges.find((e) => e.id === selectedEdgeId) ?? null,
    [filtered, selectedEdgeId],
  );

  return (
    <section
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
      aria-label={t("inventory.physicalTopology.title")}
      data-testid="physical-topology-section"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <Network className="size-4 text-muted-foreground" aria-hidden="true" />
          <h2 className="text-base font-semibold">
            {t("inventory.physicalTopology.title")}
          </h2>
          <Badge variant="outline" data-testid="physical-topology-provenance">
            {t("inventory.physicalTopology.provenanceBadge")}
          </Badge>
          {filtered && (
            <Badge
              variant="secondary"
              className="tabular-nums"
              data-testid="physical-topology-counts"
            >
              {t("inventory.physicalTopology.counts", {
                nodes: filtered.nodes.length,
                edges: filtered.edges.length,
              })}
            </Badge>
          )}
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
            <span>{t("inventory.physicalTopology.depthLabel")}</span>
            <select
              aria-label={t("inventory.physicalTopology.depthLabel")}
              value={viewState.maxHops}
              onChange={(e) => {
                updateView({ maxHops: Number(e.target.value) });
                setSelectedEdgeId(null);
              }}
              className="h-8 rounded-md border border-input bg-background px-2 text-xs text-foreground"
            >
              {[1, 2, 3].map((hops) => (
                <option key={hops} value={hops}>
                  {t("inventory.physicalTopology.hopsOption", { count: hops })}
                </option>
              ))}
            </select>
          </label>

          <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
            <span>{t("inventory.physicalTopology.groupingLabel")}</span>
            <select
              aria-label={t("inventory.physicalTopology.groupingLabel")}
              value={viewState.grouping}
              onChange={(e) =>
                updateView({
                  grouping: e.target.value as PhysicalTopologyGrouping,
                })
              }
              className="h-8 rounded-md border border-input bg-background px-2 text-xs text-foreground"
              data-testid="physical-topology-grouping"
            >
              {(["none", "site", "location", "rack"] as const).map((g) => (
                <option key={g} value={g}>
                  {t(`inventory.physicalTopology.groupings.${g}`)}
                </option>
              ))}
            </select>
          </label>

          <Button
            type="button"
            variant={viewState.showLabels ? "secondary" : "outline"}
            size="sm"
            aria-pressed={viewState.showLabels}
            onClick={() => updateView({ showLabels: !viewState.showLabels })}
            data-testid="physical-topology-labels-toggle"
          >
            <Tag className="mr-1.5 size-3.5" aria-hidden="true" />
            {t("inventory.physicalTopology.labelsToggle")}
          </Button>

          <div
            role="group"
            aria-label={t("inventory.physicalTopology.viewModeLabel")}
            className="inline-flex rounded-md border border-input bg-background p-0.5"
          >
            {(["graph", "list"] as const).map((mode: PhysicalTopologyViewMode) => (
              <Button
                key={mode}
                type="button"
                size="sm"
                variant={viewState.viewMode === mode ? "secondary" : "ghost"}
                aria-pressed={viewState.viewMode === mode}
                onClick={() => updateView({ viewMode: mode })}
                className="h-7 px-2 text-xs"
                data-testid={`physical-topology-view-${mode}`}
              >
                {mode === "graph" ? (
                  <Network className="mr-1 size-3.5" aria-hidden="true" />
                ) : (
                  <List className="mr-1 size-3.5" aria-hidden="true" />
                )}
                {t(
                  mode === "graph"
                    ? "inventory.physicalTopology.viewGraph"
                    : "inventory.physicalTopology.viewList",
                )}
              </Button>
            ))}
          </div>

          {(focusedNodeId || selectedEdgeId) && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => {
                setFocusedNodeId(null);
                setSelectedEdgeId(null);
              }}
            >
              <RefreshCw className="mr-1.5 size-3.5" aria-hidden="true" />
              {t("inventory.physicalTopology.resetFocus")}
            </Button>
          )}
        </div>
      </div>

      {graph && graph.edges.length > 0 && (
        <div
          className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-border/70 bg-muted/20 px-3 py-2 text-xs"
          data-testid="physical-topology-controls-bar"
        >
          <div className="flex flex-wrap items-center gap-1.5">
            <Layers className="size-3.5 text-muted-foreground" aria-hidden="true" />
            {SUPPORTED_PHYSICAL_LAYERS.map((layer) => {
              const active = viewState.layers.includes(layer);
              return (
                <Button
                  key={layer}
                  type="button"
                  size="sm"
                  variant={active ? "secondary" : "outline"}
                  aria-pressed={active}
                  onClick={() => toggleLayer(layer)}
                  className="h-7 px-2 text-xs tabular-nums"
                  data-testid={`physical-topology-layer-${layer}`}
                >
                  {t(`inventory.physicalTopology.layers.${layer}`)} ({layerCounts[layer]})
                </Button>
              );
            })}
          </div>

          <div
            className="flex flex-wrap items-center gap-3 text-muted-foreground"
            aria-label={t("inventory.physicalTopology.legendTitle")}
            data-testid="physical-topology-legend"
          >
            <span className="inline-flex items-center gap-1.5">
              <svg width="20" height="8" aria-hidden="true">
                <line x1="0" y1="4" x2="20" y2="4" stroke="currentColor" strokeWidth="2" />
              </svg>
              <span>{t("inventory.physicalTopology.legendCable")}</span>
            </span>
            <span className="inline-flex items-center gap-1.5">
              <svg width="20" height="8" aria-hidden="true">
                <line
                  x1="0"
                  y1="4"
                  x2="20"
                  y2="4"
                  stroke="currentColor"
                  strokeWidth="2"
                  strokeDasharray="5 3"
                />
              </svg>
              <span>{t("inventory.physicalTopology.legendCircuit")}</span>
            </span>
            <span className="inline-flex items-center gap-1.5">
              <svg width="20" height="8" aria-hidden="true">
                <line
                  x1="0"
                  y1="4"
                  x2="20"
                  y2="4"
                  stroke="currentColor"
                  strokeWidth="2"
                  strokeDasharray="2 3"
                />
              </svg>
              <span>{t("inventory.physicalTopology.legendPower")}</span>
            </span>
          </div>
        </div>
      )}

      {query.isLoading && (
        <p className="text-sm text-muted-foreground">
          {t("inventory.physicalTopology.loading")}
        </p>
      )}

      {query.isError && (
        <div
          role="alert"
          className="flex items-center gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-sm text-destructive"
        >
          <AlertTriangle className="size-4 shrink-0" aria-hidden="true" />
          <span>{t("inventory.physicalTopology.loadError")}</span>
        </div>
      )}

      {graph && graph.caps.partial && (
        <div
          role="status"
          data-testid="physical-topology-partial-alert"
          className="flex items-center gap-2 rounded-md border border-border bg-muted/50 px-3 py-2 text-sm text-foreground"
        >
          <AlertTriangle className="size-4 shrink-0 text-amber-500" aria-hidden="true" />
          <span>
            {t("inventory.physicalTopology.partialWarning", {
              traced: graph.caps.tracedEndpointCount,
              cabled: graph.caps.cabledEndpointCount,
              maxHops: graph.caps.maxHops,
            })}
          </span>
        </div>
      )}

      {graph && graph.edges.length === 0 && (
        <p className="text-sm text-muted-foreground" data-testid="physical-topology-empty">
          {t("inventory.physicalTopology.empty")}
        </p>
      )}

      {graph && filtered && graph.edges.length > 0 && filtered.edges.length === 0 && (
        <p className="text-sm text-muted-foreground" data-testid="physical-topology-filtered-empty">
          {t("inventory.physicalTopology.listEmptyFiltered")}
        </p>
      )}

      {graph && filtered && layout && filtered.edges.length > 0 && viewState.viewMode === "graph" && (
        <div className="overflow-x-auto rounded-md border border-border bg-background/60 p-2">
          <svg
            role="img"
            aria-label={t("inventory.physicalTopology.graphAria", {
              name: resource.name || resource.id,
              count: filtered.edges.length,
            })}
            viewBox={`0 0 ${layout.width} ${layout.height}`}
            className="h-auto w-full min-w-[560px]"
            data-testid="physical-topology-svg"
          >
            {layout.groups.map((group) => (
              <g key={group.key} data-testid={`physical-topology-group-${group.label}`}>
                <rect
                  x={group.x}
                  y={group.y}
                  width={group.width}
                  height={group.height}
                  rx={10}
                  className="fill-muted/25 stroke-border"
                  strokeDasharray="4 4"
                />
                <text
                  x={group.x + 12}
                  y={group.y + 18}
                  className="fill-muted-foreground text-[11px] font-medium"
                >
                  {group.label} ({group.nodeCount})
                </text>
              </g>
            ))}

            {filtered.edges.map((edge) => {
              const source = layout.byId.get(edge.sourceNodeId);
              const target = layout.byId.get(edge.targetNodeId);
              if (!source || !target) return null;
              const { d, labelX, labelY } = edgePath(source, target, edge);
              const isSelected = selectedEdgeId === edge.id;
              const isDimmed =
                focusedNodeId != null &&
                edge.sourceNodeId !== focusedNodeId &&
                edge.targetNodeId !== focusedNodeId;
              const label =
                edge.cable?.label ??
                `${edge.sourceEndpoint.label} → ${edge.targetEndpoint?.label ?? "?"}`;
              return (
                <g
                  key={edge.id}
                  role="button"
                  tabIndex={0}
                  aria-label={t("inventory.physicalTopology.edgeAria", {
                    source: edge.sourceEndpoint.label,
                    target:
                      edge.targetEndpoint?.label ??
                      t("inventory.physicalTopology.missingTarget"),
                    layer: t(`inventory.physicalTopology.layers.${edge.layer}`),
                  })}
                  onClick={() => setSelectedEdgeId(edge.id)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" || e.key === " ") {
                      e.preventDefault();
                      setSelectedEdgeId(edge.id);
                    }
                  }}
                  className="cursor-pointer focus:outline-none"
                  opacity={isDimmed ? 0.25 : 1}
                  data-testid={`physical-topology-edge-${edge.id}`}
                >
                  <path
                    d={d}
                    fill="none"
                    stroke="currentColor"
                    strokeWidth={isSelected ? 3 : 2}
                    strokeDasharray={edgeStrokeDasharray(edge)}
                    className={
                      edge.isMissingEndpoint
                        ? "text-destructive"
                        : isSelected
                          ? "text-primary"
                          : "text-muted-foreground"
                    }
                  />
                  {viewState.showLabels && (
                    <>
                      <rect
                        x={labelX - 58}
                        y={labelY - 10}
                        width={116}
                        height={20}
                        rx={4}
                        className={
                          isSelected
                            ? "fill-primary text-primary-foreground"
                            : "fill-background stroke-border"
                        }
                      />
                      <text
                        x={labelX}
                        y={labelY + 4}
                        textAnchor="middle"
                        className={
                          isSelected
                            ? "fill-primary-foreground text-[10px] font-medium"
                            : "fill-foreground text-[10px]"
                        }
                      >
                        {label.length > 18 ? `${label.slice(0, 17)}…` : label}
                      </text>
                    </>
                  )}
                </g>
              );
            })}

            {layout.nodes.map((positioned) => {
              const { node } = positioned;
              const isFocused = focusedNodeId === node.id;
              return (
                <g
                  key={node.id}
                  role="button"
                  tabIndex={0}
                  aria-label={node.label}
                  onClick={() =>
                    setFocusedNodeId((prev) => (prev === node.id ? null : node.id))
                  }
                  onKeyDown={(e) => {
                    if (e.key === "Enter" || e.key === " ") {
                      e.preventDefault();
                      setFocusedNodeId((prev) => (prev === node.id ? null : node.id));
                    }
                  }}
                  className="cursor-pointer focus:outline-none"
                  data-testid={`physical-topology-node-${node.id}`}
                >
                  <rect
                    x={positioned.x}
                    y={positioned.y}
                    width={positioned.width}
                    height={positioned.height}
                    rx={8}
                    className={
                      node.isRoot || isFocused
                        ? "fill-card stroke-primary stroke-2"
                        : "fill-card stroke-border stroke-[1.5]"
                    }
                  />
                  <text
                    x={positioned.x + 12}
                    y={positioned.y + 24}
                    className="fill-foreground text-xs font-semibold"
                  >
                    {node.label.length > 24 ? `${node.label.slice(0, 23)}…` : node.label}
                  </text>
                  <text
                    x={positioned.x + 12}
                    y={positioned.y + 44}
                    className="fill-muted-foreground text-[11px]"
                  >
                    {t(`inventory.physicalTopology.nodeKinds.${node.kind}`)}
                  </text>
                </g>
              );
            })}
          </svg>
        </div>
      )}

      {graph && filtered && filtered.edges.length > 0 && viewState.viewMode === "list" && (
        <ol
          className="flex flex-col gap-2"
          aria-label={t("inventory.physicalTopology.viewList")}
          data-testid="physical-topology-list"
        >
          {filtered.edges.map((edge) => {
            const targetNode = nodesById.get(edge.targetNodeId);
            const group = targetNode
              ? nodeGroupLabel(
                  targetNode,
                  viewState.grouping,
                  t("inventory.physicalTopology.ungrouped"),
                )
              : null;
            return (
              <li
                key={edge.id}
                className="flex flex-col gap-1.5 rounded-md border border-border bg-background/60 p-3 text-sm"
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2 font-medium">
                    <span className="break-words">
                      {edge.sourceEndpoint.label} →{" "}
                      {targetNode?.label ?? t("inventory.physicalTopology.missingTarget")}
                      {edge.targetEndpoint ? ` (${edge.targetEndpoint.label})` : ""}
                    </span>
                    <Badge variant="outline">
                      {t(`inventory.physicalTopology.layers.${edge.layer}`)}
                    </Badge>
                    {group && <Badge variant="secondary">{group}</Badge>}
                    {edge.isLoop && (
                      <Badge variant="secondary">
                        {t("inventory.physicalTopology.loopBadge")}
                      </Badge>
                    )}
                    {edge.isMissingEndpoint && (
                      <Badge variant="destructive">
                        {t("inventory.physicalTopology.missingTarget")}
                      </Badge>
                    )}
                    {edge.parallelCount > 1 && (
                      <Badge variant="secondary" className="tabular-nums">
                        {t("inventory.physicalTopology.parallelBadge", {
                          index: edge.parallelIndex + 1,
                          total: edge.parallelCount,
                        })}
                      </Badge>
                    )}
                  </div>
                  <EdgeDetailLinks edge={edge} />
                </div>
                <div className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted-foreground">
                  {edge.cable?.label && (
                    <span>
                      {t("inventory.physicalTopology.cableLabel", {
                        label: edge.cable.label,
                      })}
                    </span>
                  )}
                  <span>
                    {t("inventory.physicalTopology.hopsCount", {
                      count: edge.hopCount,
                    })}
                  </span>
                  {edge.traceState && (
                    <span>
                      {t("inventory.physicalTopology.traceState", {
                        state: edge.traceState,
                      })}
                    </span>
                  )}
                </div>
              </li>
            );
          })}
        </ol>
      )}

      {selectedEdge && viewState.viewMode === "graph" && (
        <div
          className="flex flex-col gap-2 rounded-md border border-border bg-muted/30 p-3 text-sm"
          data-testid="physical-topology-edge-detail"
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-2 font-medium">
              <Cable className="size-4 text-muted-foreground" aria-hidden="true" />
              <span>
                {selectedEdge.sourceEndpoint.label} →{" "}
                {selectedEdge.targetEndpoint?.label ??
                  t("inventory.physicalTopology.missingTarget")}
              </span>
              <Badge variant="outline">
                {t(`inventory.physicalTopology.layers.${selectedEdge.layer}`)}
              </Badge>
              {selectedEdge.isLoop && (
                <Badge variant="secondary">
                  {t("inventory.physicalTopology.loopBadge")}
                </Badge>
              )}
              {selectedEdge.parallelCount > 1 && (
                <Badge variant="secondary" className="tabular-nums">
                  {t("inventory.physicalTopology.parallelBadge", {
                    index: selectedEdge.parallelIndex + 1,
                    total: selectedEdge.parallelCount,
                  })}
                </Badge>
              )}
            </div>
            <EdgeDetailLinks edge={selectedEdge} />
          </div>

          <div className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted-foreground">
            <span>
              {t("inventory.physicalTopology.hopsCount", {
                count: selectedEdge.hopCount,
              })}
            </span>
            {selectedEdge.traceState && (
              <span>
                {t("inventory.physicalTopology.traceState", {
                  state: selectedEdge.traceState,
                })}
              </span>
            )}
            {selectedEdge.cable?.label && (
              <span>
                {t("inventory.physicalTopology.cableLabel", {
                  label: selectedEdge.cable.label,
                })}
              </span>
            )}
          </div>

          {selectedEdge.issueMessages.length > 0 && (
            <ul className="list-disc pl-5 text-xs text-destructive">
              {selectedEdge.issueMessages.map((msg, i) => (
                <li key={i}>{msg}</li>
              ))}
            </ul>
          )}
        </div>
      )}
    </section>
  );
}
