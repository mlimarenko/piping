import type { Dataflow, DataflowEndpointResponse, DataflowTransport } from "./dataflows-api";

export const FLOW_STATUSES = ["active", "draft", "disabled"] as const;

export function transportLabel(transport: DataflowTransport, t: (key: string, options?: Record<string, unknown>) => string): string {
  if (transport === "any") return t("dataflows.anyTransport");
  if (transport === "tcp_udp") return t("dataflows.transportTcpUdp");
  if (transport === "icmp") return t("dataflows.transportIcmp");
  if (transport === "icmpv6") return t("dataflows.transportIcmpv6");
  return transport.toUpperCase();
}

export type FlowStatusAggregate = {
  counts: Record<(typeof FLOW_STATUSES)[number], number>;
  status: (typeof FLOW_STATUSES)[number] | "mixed";
};

/** One owner for a bucket's status: it counts effective statuses, never the flow's own intent. */
export function aggregateFlowStatuses(flows: readonly Dataflow[]): FlowStatusAggregate {
  const counts = { active: 0, draft: 0, disabled: 0 };
  for (const flow of flows) counts[flow.effective_status] += 1;
  const present = FLOW_STATUSES.filter(status => counts[status] > 0);
  return { counts, status: present.length === 1 ? present[0]! : "mixed" };
}

/** Readable status for one bucket; graph, matrix and overview label their edges through it. */
export function flowBucketStatusLabel(summary: FlowStatusAggregate, t: (key: string, options?: Record<string, unknown>) => string): string {
  if (summary.status !== "mixed") return t(`dataflows.statuses.${summary.status}`);
  const parts = FLOW_STATUSES.filter(status => summary.counts[status] > 0).map(status => `${t(`dataflows.statuses.${status}`)} ${summary.counts[status]}`);
  return parts.length ? `${t("dataflows.mixedStatuses")}: ${parts.join(", ")}` : t("dataflows.mixedStatuses");
}

export type DataflowView = "topology" | "list";

/** One inventory object. Address selectors stay on the flows that contributed it. */
export type FlowNode = { key: string; endpoint: DataflowEndpointResponse };
export type FlowEdge = { key: string; source: string; destination: string; flows: Dataflow[] };
export type FlowGraph = { nodes: FlowNode[]; edges: FlowEdge[]; flows: Dataflow[] };

export type TopologyDirection = "incoming" | "outgoing";
export type TopologyNeighbor = { key: string; direction: TopologyDirection; node: FlowNode; edge: FlowEdge };
export type DataflowRelations = {
  center?: FlowNode;
  incoming: TopologyNeighbor[];
  outgoing: TopologyNeighbor[];
  selfEdges: FlowEdge[];
  incidentEdges: FlowEdge[];
  visibleEdges: FlowEdge[];
  incidentFlows: Dataflow[];
  neighbors: number;
  shownNeighbors: number;
  pages: number;
  page: number;
};

export type TopologyPlacement = { key: string; x: number; y: number; width: number; height: number };
export type TopologyLaneItem = TopologyPlacement & { neighbor: TopologyNeighbor; path: string };
export type TopologyLayout = {
  mode: "lanes" | "stack";
  width: number;
  height: number;
  nodeWidth: number;
  center: TopologyPlacement | null;
  incoming: TopologyLaneItem[];
  outgoing: TopologyLaneItem[];
  headers: { incoming: { x: number; y: number }; outgoing: { x: number; y: number } };
};

/** Readable floor: a graph card never renders smaller than this, whatever the viewport. */
export const MIN_NODE_HEIGHT = 80;
/** Bounded neighbourhood page; paging is always advertised instead of truncating silently. */
export const NEIGHBOR_PAGE_SIZE = 6;

const MIN_NODE_WIDTH = 200;
const MAX_NODE_WIDTH = 440;
const LANE_PADDING = 16;
const LANE_HEADER_HEIGHT = 56;
const LANE_HEADER_OFFSET = 32;
const MAX_LANE_GAP = 96;
const ROW_GAP = 16;
const MIN_LAYOUT_HEIGHT = 160;
const LANE_MIN_WIDTH = 700;

/** Graph identity is the inventory object, not its address selector or display label. */
export function dataflowObjectKey(endpoint: Pick<DataflowEndpointResponse, "object_type" | "object_id" | "tag_object_type">): string {
  return JSON.stringify([endpoint.object_type, endpoint.object_id ?? null, endpoint.tag_object_type ?? null]);
}

function compareText(left: string, right: string) {
  const a = left.toLocaleLowerCase();
  const b = right.toLocaleLowerCase();
  return a < b ? -1 : a > b ? 1 : 0;
}

function nodeTitle(node: FlowNode) {
  return node.endpoint.label ?? node.endpoint.object_id ?? node.endpoint.object_type;
}

function compareNodes(left: FlowNode, right: FlowNode) {
  return compareText(nodeTitle(left), nodeTitle(right)) || left.key.localeCompare(right.key);
}

function compareFlows(left: Dataflow, right: Dataflow) {
  return compareText(left.name, right.name) || left.id.localeCompare(right.id);
}

function connector(from: { x: number; y: number }, to: { x: number; y: number }) {
  const middle = (from.x + to.x) / 2;
  return `M ${from.x} ${from.y} C ${middle} ${from.y}, ${middle} ${to.y}, ${to.x} ${to.y}`;
}

/**
 * Builds the readable neighbourhood graph. Every object is a node even when many
 * flows reach it through different address selectors, and every flow id counts
 * once per directed object pair.
 */
export function buildDataflowGraph(flows: readonly Dataflow[]): FlowGraph {
  const nodes = new Map<string, FlowNode>();
  const buckets = new Map<string, { edge: FlowEdge; ids: Set<string> }>();
  const register = (endpoint: DataflowEndpointResponse) => {
    const key = dataflowObjectKey(endpoint);
    const node = nodes.get(key);
    if (!node) nodes.set(key, { key, endpoint });
    else if (!node.endpoint.label && endpoint.label) node.endpoint = endpoint;
    return key;
  };
  for (const flow of flows) {
    for (const source of flow.sources) {
      const sourceKey = register(source);
      for (const destination of flow.destinations) {
        const destinationKey = register(destination);
        const key = JSON.stringify([sourceKey, destinationKey]);
        const bucket = buckets.get(key) ?? { edge: { key, source: sourceKey, destination: destinationKey, flows: [] }, ids: new Set<string>() };
        if (!bucket.ids.has(flow.id)) {
          bucket.ids.add(flow.id);
          bucket.edge.flows.push(flow);
        }
        buckets.set(key, bucket);
      }
    }
  }
  const edges = [...buckets.values()].map(bucket => bucket.edge);
  for (const edge of edges) edge.flows.sort(compareFlows);
  edges.sort((left, right) => left.source.localeCompare(right.source) || left.destination.localeCompare(right.destination));
  return { nodes: [...nodes.values()].sort(compareNodes), edges, flows: [...flows] };
}

/** 1-based neighbour page from the URL; anything else is not a page selection. */
export function parseDataflowNeighborPage(value: string | null): number | null {
  if (!value || !/^[1-9]\d*$/.test(value)) return null;
  const page = Number(value);
  return Number.isSafeInteger(page) ? page : null;
}

/**
 * Selects the centred object and pages its unique neighbours. Both directions of a
 * reciprocal object stay distinct, self links never page away, and all incident
 * flows remain available to the drilldown regardless of the visible page.
 */
export function dataflowRelations(graph: FlowGraph, requested: string | null, page: number, pageSize = NEIGHBOR_PAGE_SIZE): DataflowRelations {
  const byKey = new Map(graph.nodes.map(node => [node.key, node]));
  const degrees = new Map<string, number>();
  for (const edge of graph.edges) {
    for (const key of new Set([edge.source, edge.destination])) degrees.set(key, (degrees.get(key) ?? 0) + edge.flows.length);
  }
  const busiest = [...graph.nodes].sort((left, right) => (degrees.get(right.key) ?? 0) - (degrees.get(left.key) ?? 0) || compareNodes(left, right))[0];
  const center = (requested ? byKey.get(requested) : undefined) ?? busiest;
  const neighborOf = (edge: FlowEdge) => byKey.get(edge.source === center?.key ? edge.destination : edge.source);
  const incidentEdges = center
    ? graph.edges
      .filter(edge => edge.source === center.key || edge.destination === center.key)
      .sort((left, right) => {
        const leftNode = neighborOf(left);
        const rightNode = neighborOf(right);
        if (leftNode && rightNode) {
          const compared = compareNodes(leftNode, rightNode);
          if (compared) return compared;
        }
        return left.key.localeCompare(right.key);
      })
    : [];
  const neighborKeys: string[] = [];
  const seen = new Set<string>();
  for (const edge of incidentEdges) {
    for (const key of [edge.source, edge.destination]) {
      if (key === center?.key || seen.has(key)) continue;
      seen.add(key);
      neighborKeys.push(key);
    }
  }
  const pages = Math.max(1, Math.ceil(neighborKeys.length / pageSize));
  const requestedPage = Number.isFinite(page) ? Math.trunc(page) : 0;
  const current = Math.min(Math.max(0, requestedPage), pages - 1);
  const visible = new Set(neighborKeys.slice(current * pageSize, (current + 1) * pageSize));
  const incoming: TopologyNeighbor[] = [];
  const outgoing: TopologyNeighbor[] = [];
  for (const edge of incidentEdges) {
    if (edge.source === edge.destination) continue;
    if (edge.destination === center?.key && visible.has(edge.source)) {
      const node = byKey.get(edge.source);
      if (node) incoming.push({ key: `${edge.key}:incoming`, direction: "incoming", node, edge });
    }
    if (edge.source === center?.key && visible.has(edge.destination)) {
      const node = byKey.get(edge.destination);
      if (node) outgoing.push({ key: `${edge.key}:outgoing`, direction: "outgoing", node, edge });
    }
  }
  const selfEdges = incidentEdges.filter(edge => edge.source === center?.key && edge.destination === center.key);
  const incidentFlows = [...new Map(incidentEdges.flatMap(edge => edge.flows).map(flow => [flow.id, flow])).values()].sort(compareFlows);
  return {
    center,
    incoming,
    outgoing,
    selfEdges,
    incidentEdges,
    visibleEdges: [...incoming, ...outgoing].map(item => item.edge).concat(selfEdges),
    incidentFlows,
    neighbors: neighborKeys.length,
    shownNeighbors: visible.size,
    pages,
    page: current,
  };
}

/**
 * Places the centred object between separate incoming and outgoing lanes. Each
 * card keeps its measured height and the centre is sized independently; arrows
 * end at the real card centres. Below the lane threshold the caller renders the
 * same relations as a stacked column, so text is never scaled down.
 */
export function layoutDataflowTopology(relations: DataflowRelations, availableWidth: number, heights: ReadonlyMap<string, number> = new Map()): TopologyLayout {
  const width = Math.max(320, availableWidth);
  const heightOf = (key: string) => Math.max(MIN_NODE_HEIGHT, Math.round(heights.get(key) ?? MIN_NODE_HEIGHT));
  if (width < LANE_MIN_WIDTH) {
    return {
      mode: "stack",
      width,
      height: 0,
      nodeWidth: Math.min(360, width - 24),
      center: null,
      incoming: [],
      outgoing: [],
      headers: { incoming: { x: 0, y: 0 }, outgoing: { x: 0, y: 0 } },
    };
  }
  const columns = 1 + Number(relations.incoming.length > 0) + Number(relations.outgoing.length > 0);
  const gaps = columns - 1;
  const nodeWidth = Math.min(MAX_NODE_WIDTH, Math.max(MIN_NODE_WIDTH, Math.floor((width - LANE_PADDING * 2 - MAX_LANE_GAP * gaps) / columns)));
  const gap = gaps ? Math.min(MAX_LANE_GAP, Math.max(0, (width - LANE_PADDING * 2 - nodeWidth * columns) / gaps)) : 0;
  const left = (width - nodeWidth * columns - gap * gaps) / 2;
  const centerX = left + nodeWidth / 2 + (relations.incoming.length > 0 ? nodeWidth + gap : 0);
  const leftX = centerX - nodeWidth - gap;
  const rightX = centerX + nodeWidth + gap;
  const rows = Math.max(relations.incoming.length, relations.outgoing.length);
  // Keyed by rendered card, not by object: a reciprocal neighbour renders once
  // per direction with different traffic labels, so its two heights can differ.
  const rowHeights = Array.from({ length: rows }, (_, index) => {
    const incoming = relations.incoming[index];
    const outgoing = relations.outgoing[index];
    return Math.max(incoming ? heightOf(incoming.key) : 0, outgoing ? heightOf(outgoing.key) : 0);
  });
  const rowTops: number[] = [];
  let cursor = LANE_HEADER_HEIGHT;
  for (const rowHeight of rowHeights) {
    rowTops.push(cursor);
    cursor += rowHeight + ROW_GAP;
  }
  const contentBottom = rows > 0 ? cursor - ROW_GAP : LANE_HEADER_HEIGHT;
  const centerHeight = relations.center ? heightOf(relations.center.key) : MIN_NODE_HEIGHT;
  const rawCenterY = (LANE_HEADER_HEIGHT + contentBottom) / 2;
  const minCenterY = LANE_HEADER_HEIGHT + centerHeight / 2;
  const maxCenterY = Math.max(minCenterY, contentBottom - centerHeight / 2);
  const centerY = Math.min(Math.max(rawCenterY, minCenterY), maxCenterY);
  const shift = centerY - rawCenterY;
  const rowY = (index: number) => (rowTops[index] ?? LANE_HEADER_HEIGHT) + (rowHeights[index] ?? 0) / 2 + shift;
  const incoming = relations.incoming.map((neighbor, index) => {
    const y = rowY(index);
    return {
      key: neighbor.key,
      neighbor,
      x: leftX,
      y,
      width: nodeWidth,
      height: heightOf(neighbor.key),
      path: connector({ x: leftX + nodeWidth / 2, y }, { x: centerX - nodeWidth / 2, y: centerY }),
    };
  });
  const outgoing = relations.outgoing.map((neighbor, index) => {
    const y = rowY(index);
    return {
      key: neighbor.key,
      neighbor,
      x: rightX,
      y,
      width: nodeWidth,
      height: heightOf(neighbor.key),
      path: connector({ x: centerX + nodeWidth / 2, y: centerY }, { x: rightX - nodeWidth / 2, y }),
    };
  });
  return {
    mode: "lanes",
    width,
    height: Math.max(MIN_LAYOUT_HEIGHT, Math.max(contentBottom + shift, centerY + centerHeight / 2) + LANE_PADDING),
    nodeWidth,
    center: relations.center ? { key: relations.center.key, x: centerX, y: centerY, width: nodeWidth, height: centerHeight } : null,
    incoming,
    outgoing,
    headers: {
      incoming: { x: leftX, y: LANE_HEADER_OFFSET },
      outgoing: { x: rightX, y: LANE_HEADER_OFFSET },
    },
  };
}
