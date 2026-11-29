import { useCallback, useId, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent } from "react";
import { useTranslation } from "react-i18next";
import { Globe, Layers, Network, Server, Waypoints } from "lucide-react";
import { Hint } from "@/shared/ui-shared/Hint";
import { cn } from "@/shared/lib/utils";
import { FlowStatus, FlowStatusLine, FlowTrafficSummary } from "./DataflowConnection";
import { endpointDisplayName, endpointTypeLabel } from "./dataflowEndpoints";
import { aggregateFlowStatuses, layoutDataflowTopology, MIN_NODE_HEIGHT, type DataflowRelations, type FlowEdge, type FlowGraph, type FlowNode } from "./dataflowVisualization";

const PAN_STEP = 60;

function NodeIcon({ node }: Readonly<{ node: FlowNode }>) {
  const type = node.endpoint.object_type;
  const Icon = type === "internet" ? Globe : type === "all" ? Network : type === "dcim.device" || type === "virtualization.virtualmachine" ? Server : type === "ipam.service" ? Layers : Waypoints;
  return <Icon aria-hidden="true" className="mt-0.5 size-4 shrink-0 text-status-info" />;
}

function FlowChip({ edge, nameOf, active, selectedFlowId, onSelect }: Readonly<{
  edge: FlowEdge;
  nameOf: (key: string) => string;
  active: boolean;
  selectedFlowId?: string;
  onSelect: (key: string) => void;
}>) {
  const { t } = useTranslation();
  const first = edge.flows[0];
  if (!first) return null;
  const { status } = aggregateFlowStatuses(edge.flows);
  const containsSelected = !!selectedFlowId && edge.flows.some(flow => flow.id === selectedFlowId);
  return <button
    type="button"
    aria-pressed={active}
    aria-current={containsSelected ? "true" : undefined}
    aria-label={t("dataflows.edgeBucket", { source: nameOf(edge.source), destination: nameOf(edge.destination), count: edge.flows.length })}
    onClick={() => onSelect(edge.key)}
    className={cn(
      "flex min-h-8 w-full min-w-0 max-w-full flex-col gap-1 rounded-md border bg-background px-2 py-1 text-left hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring",
      active ? "border-primary bg-accent" : "border-border",
      containsSelected && "selection-ring",
    )}
  >
    <FlowTrafficSummary flows={edge.flows} />
    <span className="flex w-full min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground">
      {edge.flows.length > 1 && <span className="tabular-nums">{t("dataflows.flowCount", { count: edge.flows.length })}</span>}
      {edge.flows.length === 1
        ? <FlowStatus flow={first} />
        : <span className="min-w-0 break-words font-medium text-foreground [overflow-wrap:anywhere]">{status === "mixed" ? t("dataflows.mixedStatuses") : t(`dataflows.statuses.${status}`)}</span>}
    </span>
  </button>;
}

function ObjectCard({ node, edge, internalEdges, focused, activeEdgeKey, selectedFlowId, nameOf, onFocus, onEdgeSelect, measureKey, className }: Readonly<{
  node: FlowNode;
  edge?: FlowEdge;
  internalEdges?: FlowEdge[];
  focused: boolean;
  activeEdgeKey: string | null;
  selectedFlowId?: string;
  nameOf: (key: string) => string;
  onFocus: (key: string) => void;
  onEdgeSelect: (key: string) => void;
  measureKey: string;
  className?: string;
}>) {
  const { t } = useTranslation();
  const name = endpointDisplayName(node.endpoint, t);
  const type = endpointTypeLabel(node.endpoint, t);
  return <div
    className={cn(
      "flex h-full min-w-0 items-start rounded-lg border bg-card p-2 shadow-sm",
      focused ? "border-primary bg-accent/40 selection-ring" : "border-border",
      className,
    )}
  >
    <div data-node-key={measureKey} className="flex min-w-0 flex-1 flex-col gap-1.5">
      <Hint content={`${name} · ${node.endpoint.object_id ?? type}`}>
        <button
          type="button"
          aria-pressed={focused}
          aria-label={t("dataflows.highlightEndpoint", { name })}
          onClick={() => onFocus(node.key)}
          className="flex w-full min-w-0 items-start gap-2 rounded-md px-1.5 py-1.5 text-left transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
        >
          <NodeIcon node={node} />
          <span className="flex min-w-0 flex-col gap-0.5">
            <span className="break-words text-sm font-medium leading-5 [overflow-wrap:anywhere]">{name}</span>
            <span className="break-words text-[13px] leading-4 text-muted-foreground [overflow-wrap:anywhere]">{type}</span>
          </span>
        </button>
      </Hint>
      {edge && <FlowChip edge={edge} nameOf={nameOf} active={activeEdgeKey === edge.key} selectedFlowId={selectedFlowId} onSelect={onEdgeSelect} />}
      {internalEdges && internalEdges.length > 0 && <div className="flex min-w-0 flex-col gap-1 border-t border-border pt-1.5">
        <span className="text-[13px] font-medium text-muted-foreground">{t("dataflows.internalFlow")}</span>
        {internalEdges.map(item => <FlowChip key={item.key} edge={item} nameOf={nameOf} active={activeEdgeKey === item.key} selectedFlowId={selectedFlowId} onSelect={onEdgeSelect} />)}
      </div>}
    </div>
  </div>;
}

function sameHeights(left: ReadonlyMap<string, number>, right: ReadonlyMap<string, number>) {
  if (left.size !== right.size) return false;
  for (const [key, value] of left) if (right.get(key) !== value) return false;
  return true;
}

export default function DataflowTopology({ graph, relations, selectedEdgeKey, selectedFlowId, onFocus, onEdgeSelect }: Readonly<{
  graph: FlowGraph;
  relations: DataflowRelations;
  selectedEdgeKey: string | null;
  selectedFlowId?: string;
  onFocus: (key: string) => void;
  onEdgeSelect: (key: string) => void;
}>) {
  const { t } = useTranslation();
  const arrow = useId().replaceAll(":", "");
  const canvas = useRef<HTMLElement>(null);
  const [width, setWidth] = useState(1120);
  const [heights, setHeights] = useState<ReadonlyMap<string, number>>(() => new Map());
  const byKey = useMemo(() => new Map(graph.nodes.map(node => [node.key, node])), [graph.nodes]);
  const nameOf = useCallback((key: string) => {
    const node = byKey.get(key);
    return node ? endpointDisplayName(node.endpoint, t) : t("dataflows.unresolved");
  }, [byKey, t]);
  const layout = layoutDataflowTopology(relations, width, heights);

  useLayoutEffect(() => {
    const element = canvas.current;
    if (!element) return;
    const measure = () => {
      const next = Math.round(element.clientWidth);
      if (next > 0) setWidth(previous => previous === next ? previous : next);
    };
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  useLayoutEffect(() => {
    const contents = Array.from(canvas.current?.querySelectorAll<HTMLElement>("[data-node-key]") ?? []);
    if (!contents.length) {
      setHeights(previous => previous.size === 0 ? previous : new Map());
      return;
    }
    const measure = () => {
      const next = new Map<string, number>();
      for (const element of contents) {
        const key = element.dataset.nodeKey;
        if (key) next.set(key, Math.max(MIN_NODE_HEIGHT, element.scrollHeight + 20));
      }
      setHeights(previous => sameHeights(previous, next) ? previous : next);
    };
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    contents.forEach(element => observer.observe(element));
    return () => observer.disconnect();
  }, [relations, width, layout.mode]);

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (event.target !== event.currentTarget) return;
    if (event.key === "ArrowLeft") { event.preventDefault(); event.currentTarget.scrollLeft -= PAN_STEP; return; }
    if (event.key === "ArrowRight") { event.preventDefault(); event.currentTarget.scrollLeft += PAN_STEP; return; }
    if (event.key === "ArrowUp") { event.preventDefault(); event.currentTarget.scrollTop -= PAN_STEP; return; }
    if (event.key === "ArrowDown") { event.preventDefault(); event.currentTarget.scrollTop += PAN_STEP; }
  };

  const card = (node: FlowNode, measureKey: string, edge?: FlowEdge, className?: string) => <ObjectCard
    node={node}
    edge={edge}
    internalEdges={relations.center?.key === node.key ? relations.selfEdges : undefined}
    focused={relations.center?.key === node.key}
    activeEdgeKey={selectedEdgeKey}
    selectedFlowId={selectedFlowId}
    nameOf={nameOf}
    onFocus={onFocus}
    onEdgeSelect={onEdgeSelect}
    measureKey={measureKey}
    className={className}
  />;

  return <section
    ref={canvas}
    aria-label={t("dataflows.explorerCanvas", { defaultValue: "Object neighborhood" })}
    tabIndex={0}
    onKeyDown={onKeyDown}
    className="relative h-[clamp(360px,55dvh,600px)] overflow-auto overscroll-contain bg-muted/20 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
  >
    <div className="flex min-h-full w-full">
      {layout.mode === "lanes" ? <svg width={layout.width} height={layout.height} className="m-auto block text-foreground">
        <defs><marker id={arrow} viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" markerUnits="userSpaceOnUse" orient="auto-start-reverse"><path d="M 0 0 L 10 5 L 0 10 z" fill="currentColor" /></marker></defs>
        {[...layout.incoming, ...layout.outgoing].map(item => <FlowStatusLine
          key={item.key}
          status={aggregateFlowStatuses(item.neighbor.edge.flows).status}
          pointerEvents="none"
          d={item.path}
          strokeWidth={2}
          markerEnd={`url(#${arrow})`}
        />)}
       {relations.incoming.length > 0 && <text x={layout.headers.incoming.x} y={layout.headers.incoming.y} fontSize={13} textAnchor="middle" fill="currentColor" className="font-medium text-muted-foreground">{t("dataflows.incomingTitle")}</text>}
       {relations.outgoing.length > 0 && <text x={layout.headers.outgoing.x} y={layout.headers.outgoing.y} fontSize={13} textAnchor="middle" fill="currentColor" className="font-medium text-muted-foreground">{t("dataflows.outgoingTitle")}</text>}
        <g role="group" aria-label={t("dataflows.incomingTitle")}>
          {layout.incoming.map(item => <foreignObject key={item.key} x={item.x - item.width / 2} y={item.y - item.height / 2} width={item.width} height={item.height}>{card(item.neighbor.node, item.key, item.neighbor.edge, "size-full")}</foreignObject>)}
        </g>
        <g role="group" aria-label={relations.center ? t("dataflows.inspectObject", { name: nameOf(relations.center.key) }) : t("dataflows.bucketTitle")}>
          {relations.center && layout.center && <foreignObject x={layout.center.x - layout.center.width / 2} y={layout.center.y - layout.center.height / 2} width={layout.center.width} height={layout.center.height}>{card(relations.center, relations.center.key, undefined, "size-full")}</foreignObject>}
        </g>
        <g role="group" aria-label={t("dataflows.outgoingTitle")}>
          {layout.outgoing.map(item => <foreignObject key={item.key} x={item.x - item.width / 2} y={item.y - item.height / 2} width={item.width} height={item.height}>{card(item.neighbor.node, item.key, item.neighbor.edge, "size-full")}</foreignObject>)}
        </g>
      </svg> : <div className="m-auto flex w-full max-w-3xl flex-col gap-3 p-3">
        {relations.center && <div>{card(relations.center, relations.center.key, undefined, "w-full")}</div>}
        {relations.incoming.length > 0 && <section className="flex flex-col gap-2" aria-label={t("dataflows.incomingTitle")}>
          <h3 className="text-sm font-medium">{t("dataflows.incomingTitle")}</h3>
          <ul className="flex flex-col gap-2">{relations.incoming.map(item => <li key={item.key}>{card(item.node, item.key, item.edge, "w-full")}</li>)}</ul>
        </section>}
        {relations.outgoing.length > 0 && <section className="flex flex-col gap-2" aria-label={t("dataflows.outgoingTitle")}>
          <h3 className="text-sm font-medium">{t("dataflows.outgoingTitle")}</h3>
          <ul className="flex flex-col gap-2">{relations.outgoing.map(item => <li key={item.key}>{card(item.node, item.key, item.edge, "w-full")}</li>)}</ul>
        </section>}
      </div>}
    </div>
  </section>;
}
