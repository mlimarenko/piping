import type {
  CablingCableSummary,
  CablingEndpointItem,
  CablingEndpointKind,
  CablingEndpointRef,
  CablingTrace,
  CablingTraceState,
} from "../../api";
import type { InventoryEntityKey } from "@/shared/api/types";

export const PHYSICAL_TOPOLOGY_MAX_ENDPOINTS = 100;
export const PHYSICAL_TOPOLOGY_MAX_TRACED_ENDPOINTS = 24;
export const PHYSICAL_TOPOLOGY_DEFAULT_MAX_HOPS = 2;

export type PhysicalTopologyLayer = "cable" | "circuit" | "power";
export type PhysicalTopologyGrouping = "none" | "site" | "location" | "rack";

export const SUPPORTED_PHYSICAL_LAYERS: readonly PhysicalTopologyLayer[] = [
  "cable",
  "circuit",
  "power",
];

export interface PhysicalTopologyRootDevice {
  id: string;
  name: string;
  site?: string | null;
  location?: string | null;
  rack?: string | null;
}

export interface PhysicalTopologyNode {
  id: string;
  label: string;
  kind: "device" | "circuit" | "power-panel" | "endpoint" | "unresolved";
  entity?: InventoryEntityKey;
  resourceId?: string;
  isRoot: boolean;
  siteName: string | null;
  locationName: string | null;
  rackName: string | null;
  provenance: "inventory.cabling";
}

export interface PhysicalTopologyEdge {
  id: string;
  sourceNodeId: string;
  targetNodeId: string;
  layer: PhysicalTopologyLayer;
  sourceEndpoint: CablingEndpointRef;
  targetEndpoint: CablingEndpointRef | null;
  cable: CablingCableSummary | null;
  traceState: CablingTraceState | null;
  hopCount: number;
  intermediateCount: number;
  isLoop: boolean;
  isMissingEndpoint: boolean;
  parallelIndex: number;
  parallelCount: number;
  issueMessages: string[];
  provenance: "inventory.cabling";
}

export interface PhysicalTopologyCaps {
  maxEndpoints: number;
  maxTracedEndpoints: number;
  maxHops: number;
  totalEndpoints: number;
  cabledEndpointCount: number;
  tracedEndpointCount: number;
  endpointsTruncated: boolean;
  tracesCapped: boolean;
  anyTraceTruncated: boolean;
  partial: boolean;
}

export interface PhysicalTopologyGraph {
  rootId: string;
  nodes: PhysicalTopologyNode[];
  edges: PhysicalTopologyEdge[];
  caps: PhysicalTopologyCaps;
}

export function endpointKindToEntity(kind: CablingEndpointKind): InventoryEntityKey | undefined {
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
      return undefined;
  }
}

export function classifyPhysicalLayer(
  sourceKind: CablingEndpointKind,
  targetKind: CablingEndpointKind | null,
  hasCircuitSegment: boolean,
): PhysicalTopologyLayer {
  if (
    hasCircuitSegment ||
    sourceKind === "circuit-termination" ||
    targetKind === "circuit-termination"
  ) {
    return "circuit";
  }
  const isPower = (k: CablingEndpointKind | null) =>
    k === "power-port" || k === "power-outlet" || k === "power-feed";
  if (isPower(sourceKind) || isPower(targetKind)) {
    return "power";
  }
  return "cable";
}

function linkEntityToInventoryKey(entity: string): InventoryEntityKey | undefined {
  switch (entity) {
    case "devices":
    case "dcim.device":
    case "Devices":
      return "Devices";
    case "circuits":
    case "circuits.circuit":
    case "Circuits":
      return "Circuits";
    case "power-panels":
    case "dcim.powerpanel":
    case "Power Panels":
      return "Power Panels";
    default:
      return undefined;
  }
}

function linkEntityToNodeKind(entity: string): PhysicalTopologyNode["kind"] {
  const key = linkEntityToInventoryKey(entity);
  if (key === "Devices") return "device";
  if (key === "Circuits") return "circuit";
  if (key === "Power Panels") return "power-panel";
  return "endpoint";
}

export function buildPhysicalNeighborhood(input: {
  rootDevice: PhysicalTopologyRootDevice;
  endpoints: CablingEndpointItem[];
  totalEndpoints: number;
  tracesByEndpointId: ReadonlyMap<string, CablingTrace>;
  maxEndpoints?: number;
  maxTracedEndpoints?: number;
  maxHops?: number;
}): PhysicalTopologyGraph {
  const maxEndpoints = input.maxEndpoints ?? PHYSICAL_TOPOLOGY_MAX_ENDPOINTS;
  const maxTracedEndpoints = input.maxTracedEndpoints ?? PHYSICAL_TOPOLOGY_MAX_TRACED_ENDPOINTS;
  const maxHops = input.maxHops ?? PHYSICAL_TOPOLOGY_DEFAULT_MAX_HOPS;

  const rootNodeId = `device:${input.rootDevice.id}`;
  const nodesMap = new Map<string, PhysicalTopologyNode>();
  nodesMap.set(rootNodeId, {
    id: rootNodeId,
    label: input.rootDevice.name,
    kind: "device",
    entity: "Devices",
    resourceId: input.rootDevice.id,
    isRoot: true,
    siteName: input.rootDevice.site ?? null,
    locationName: input.rootDevice.location ?? null,
    rackName: input.rootDevice.rack ?? null,
    provenance: "inventory.cabling",
  });

  const cabledEndpoints = input.endpoints.filter(
    (item) => item.link_state === "cabled" || item.cable != null,
  );
  const edges: PhysicalTopologyEdge[] = [];
  let anyTraceTruncated = false;

  for (const item of cabledEndpoints) {
    const trace = input.tracesByEndpointId.get(item.endpoint.id);
    if (!trace) continue;

    if (trace.issues.some((iss) => iss.code === "trace-truncated")) {
      anyTraceTruncated = true;
    }

    const segments = trace.segments;
    const lastSeg = segments.length > 0 ? segments[segments.length - 1] : undefined;
    const farEndpoint = lastSeg?.to ?? null;
    const hasCircuitSegment = segments.some(
      (s) => s.from.kind === "circuit-termination" || s.to?.kind === "circuit-termination",
    );
    const layer = classifyPhysicalLayer(
      item.endpoint.kind,
      farEndpoint?.kind ?? null,
      hasCircuitSegment,
    );

    const isMissingEndpoint =
      farEndpoint == null ||
      trace.issues.some((i) => i.code === "open-end" || i.code === "dangling-reference");

    // Pick a peer parent from trace.related_links that is not the root device itself.
    const peerLink = trace.related_links.find(
      (link) =>
        !(linkEntityToInventoryKey(link.entity) === "Devices" && link.id === input.rootDevice.id) &&
        linkEntityToInventoryKey(link.entity) !== undefined,
    );

    let targetNodeId: string;
    if (isMissingEndpoint && !farEndpoint) {
      targetNodeId = `unresolved:${item.endpoint.id}`;
      if (!nodesMap.has(targetNodeId)) {
        nodesMap.set(targetNodeId, {
          id: targetNodeId,
          label: item.cable?.label ?? item.endpoint.label,
          kind: "unresolved",
          isRoot: false,
          siteName: item.location.site?.label ?? null,
          locationName: item.location.location?.label ?? null,
          rackName: item.location.rack?.label ?? null,
          provenance: "inventory.cabling",
        });
      }
    } else if (peerLink) {
      const entity = linkEntityToInventoryKey(peerLink.entity);
      const nodeKind = linkEntityToNodeKind(peerLink.entity);
      targetNodeId = `${nodeKind}:${peerLink.id}`;
      if (!nodesMap.has(targetNodeId)) {
        nodesMap.set(targetNodeId, {
          id: targetNodeId,
          label: peerLink.label ?? peerLink.id,
          kind: nodeKind,
          entity,
          resourceId: peerLink.id,
          isRoot: false,
          siteName: item.location.site?.label ?? null,
          locationName: item.location.location?.label ?? null,
          rackName: item.location.rack?.label ?? null,
          provenance: "inventory.cabling",
        });
      }
    } else if (farEndpoint) {
      // Check if farEndpoint belongs to the root device (self-loop).
      const isSelfEndpoint = input.endpoints.some((e) => e.endpoint.id === farEndpoint.id);
      if (isSelfEndpoint) {
        targetNodeId = rootNodeId;
      } else {
        targetNodeId = `endpoint:${farEndpoint.kind}:${farEndpoint.id}`;
        if (!nodesMap.has(targetNodeId)) {
          nodesMap.set(targetNodeId, {
            id: targetNodeId,
            label: farEndpoint.label,
            kind: "endpoint",
            entity: endpointKindToEntity(farEndpoint.kind),
            resourceId: farEndpoint.id,
            isRoot: false,
            siteName: item.location.site?.label ?? null,
            locationName: item.location.location?.label ?? null,
            rackName: item.location.rack?.label ?? null,
            provenance: "inventory.cabling",
          });
        }
      }
    } else {
      targetNodeId = rootNodeId;
    }

    const firstCable = segments.find((s) => s.cable != null)?.cable ?? item.cable ?? null;
    edges.push({
      id: `${item.endpoint.id}::${targetNodeId}::${firstCable?.id ?? "direct"}`,
      sourceNodeId: rootNodeId,
      targetNodeId,
      layer,
      sourceEndpoint: item.endpoint,
      targetEndpoint: farEndpoint,
      cable: firstCable,
      traceState: trace.state ?? item.trace_state ?? null,
      hopCount: trace.summary.hop_count,
      intermediateCount: Math.max(0, segments.length - 1),
      isLoop: targetNodeId === rootNodeId,
      isMissingEndpoint,
      parallelIndex: 0,
      parallelCount: 1,
      issueMessages: trace.issues.map((i) => i.message),
      provenance: "inventory.cabling",
    });
  }

  // Deterministic ordering & parallel-edge indexing.
  edges.sort((a, b) => {
    const kA = `${a.targetNodeId}|${a.layer}|${a.sourceEndpoint.label}|${a.id}`;
    const kB = `${b.targetNodeId}|${b.layer}|${b.sourceEndpoint.label}|${b.id}`;
    return kA.localeCompare(kB);
  });

  const pairBuckets = new Map<string, PhysicalTopologyEdge[]>();
  for (const edge of edges) {
    const pairKey = [edge.sourceNodeId, edge.targetNodeId].sort().join("<->");
    const bucket = pairBuckets.get(pairKey) ?? [];
    bucket.push(edge);
    pairBuckets.set(pairKey, bucket);
  }
  for (const bucket of pairBuckets.values()) {
    bucket.forEach((edge, idx) => {
      edge.parallelIndex = idx;
      edge.parallelCount = bucket.length;
    });
  }

  const nodes = Array.from(nodesMap.values()).sort((a, b) => {
    if (a.isRoot !== b.isRoot) return a.isRoot ? -1 : 1;
    const kindCmp = a.kind.localeCompare(b.kind);
    if (kindCmp !== 0) return kindCmp;
    const labelCmp = a.label.localeCompare(b.label);
    if (labelCmp !== 0) return labelCmp;
    return a.id.localeCompare(b.id);
  });

  const endpointsTruncated = input.totalEndpoints > input.endpoints.length;
  const tracesCapped = cabledEndpoints.length > input.tracesByEndpointId.size;
  const partial = endpointsTruncated || tracesCapped || anyTraceTruncated;

  return {
    rootId: rootNodeId,
    nodes,
    edges,
    caps: {
      maxEndpoints,
      maxTracedEndpoints,
      maxHops,
      totalEndpoints: input.totalEndpoints,
      cabledEndpointCount: cabledEndpoints.length,
      tracedEndpointCount: input.tracesByEndpointId.size,
      endpointsTruncated,
      tracesCapped,
      anyTraceTruncated,
      partial,
    },
  };
}

export interface PositionedTopologyNode {
  node: PhysicalTopologyNode;
  x: number;
  y: number;
  width: number;
  height: number;
  groupLabel: string | null;
}

export interface TopologyGroupBox {
  key: string;
  label: string;
  x: number;
  y: number;
  width: number;
  height: number;
  nodeCount: number;
}

export interface PhysicalTopologyLayout {
  width: number;
  height: number;
  nodes: PositionedTopologyNode[];
  groups: TopologyGroupBox[];
  byId: ReadonlyMap<string, PositionedTopologyNode>;
}

export function nodeGroupLabel(
  node: PhysicalTopologyNode,
  grouping: PhysicalTopologyGrouping,
  ungroupedLabel: string,
): string | null {
  if (grouping === "none" || node.isRoot) return null;
  const raw =
    grouping === "site"
      ? node.siteName
      : grouping === "location"
        ? node.locationName
        : node.rackName;
  return raw && raw.trim() ? raw.trim() : ungroupedLabel;
}

export function layoutPhysicalTopology(
  nodes: readonly PhysicalTopologyNode[],
  grouping: PhysicalTopologyGrouping,
  ungroupedLabel: string,
  canvasWidth = 760,
): PhysicalTopologyLayout {
  const nodeWidth = 220;
  const nodeHeight = 64;
  const paddingX = 28;
  const paddingY = 28;
  const gapY = 18;
  const groupPadX = 14;
  const groupPadTop = 28;
  const groupPadBottom = 14;
  const groupGapY = 20;

  const width = Math.max(600, canvasWidth);
  const rootX = paddingX;
  const neighborX = width - paddingX - nodeWidth - (grouping === "none" ? 0 : groupPadX);

  const rootNode = nodes.find((n) => n.isRoot);
  const neighbors = nodes.filter((n) => !n.isRoot);

  const positioned: PositionedTopologyNode[] = [];
  const groups: TopologyGroupBox[] = [];

  let cursorY = paddingY;

  if (grouping === "none") {
    for (const neighbor of neighbors) {
      positioned.push({
        node: neighbor,
        x: neighborX,
        y: cursorY,
        width: nodeWidth,
        height: nodeHeight,
        groupLabel: null,
      });
      cursorY += nodeHeight + gapY;
    }
  } else {
    const grouped = new Map<string, PhysicalTopologyNode[]>();
    for (const neighbor of neighbors) {
      const label = nodeGroupLabel(neighbor, grouping, ungroupedLabel) ?? ungroupedLabel;
      const bucket = grouped.get(label) ?? [];
      bucket.push(neighbor);
      grouped.set(label, bucket);
    }
    const sortedGroups = Array.from(grouped.entries()).sort(([a], [b]) => a.localeCompare(b));
    for (const [label, members] of sortedGroups) {
      const boxTop = cursorY;
      cursorY += groupPadTop;
      for (const neighbor of members) {
        positioned.push({
          node: neighbor,
          x: neighborX,
          y: cursorY,
          width: nodeWidth,
          height: nodeHeight,
          groupLabel: label,
        });
        cursorY += nodeHeight + gapY;
      }
      const boxBottom = cursorY - gapY + groupPadBottom;
      groups.push({
        key: `${grouping}:${label}`,
        label,
        x: neighborX - groupPadX,
        y: boxTop,
        width: nodeWidth + groupPadX * 2,
        height: Math.max(nodeHeight + groupPadTop + groupPadBottom, boxBottom - boxTop),
        nodeCount: members.length,
      });
      cursorY = boxBottom + groupGapY;
    }
  }

  const contentHeight = Math.max(cursorY + paddingY, nodeHeight + paddingY * 2 + 40);
  if (rootNode) {
    const rootY = Math.max(paddingY, Math.round((contentHeight - nodeHeight) / 2));
    positioned.unshift({
      node: rootNode,
      x: rootX,
      y: rootY,
      width: nodeWidth,
      height: nodeHeight,
      groupLabel: null,
    });
  }

  const byId = new Map<string, PositionedTopologyNode>(positioned.map((p) => [p.node.id, p]));
  return {
    width,
    height: contentHeight,
    nodes: positioned,
    groups,
    byId,
  };
}

export function edgePath(
  source: PositionedTopologyNode,
  target: PositionedTopologyNode,
  edge: PhysicalTopologyEdge,
): { d: string; labelX: number; labelY: number } {
  if (edge.isLoop || source.node.id === target.node.id) {
    const sx = source.x + source.width;
    const sy = source.y + 18;
    const ex = source.x + source.width;
    const ey = source.y + source.height - 18;
    const spread = 46 + edge.parallelIndex * 22;
    return {
      d: `M ${sx} ${sy} C ${sx + spread} ${sy - 20}, ${ex + spread} ${ey + 20}, ${ex} ${ey}`,
      labelX: sx + spread * 0.78,
      labelY: (sy + ey) / 2,
    };
  }
  const sx = source.x + source.width;
  const sy = source.y + source.height / 2;
  const tx = target.x;
  const ty = target.y + target.height / 2;
  const midX = (sx + tx) / 2;
  const offset =
    edge.parallelCount > 1
      ? (edge.parallelIndex - (edge.parallelCount - 1) / 2) * 26
      : 0;
  const ctrlY = (sy + ty) / 2 + offset;
  return {
    d: `M ${sx} ${sy} Q ${midX} ${ctrlY}, ${tx} ${ty}`,
    labelX: midX,
    labelY: ctrlY,
  };
}

export type PhysicalTopologyViewMode = "graph" | "list";

export interface PhysicalTopologyViewState {
  layers: PhysicalTopologyLayer[];
  grouping: PhysicalTopologyGrouping;
  viewMode: PhysicalTopologyViewMode;
  showLabels: boolean;
  maxHops: number;
}

const VALID_GROUPINGS: readonly PhysicalTopologyGrouping[] = [
  "none",
  "site",
  "location",
  "rack",
];

export function parsePhysicalTopologyViewParams(
  params: URLSearchParams,
): PhysicalTopologyViewState {
  const rawLayers = params.get("topoLayers");
  let layers: PhysicalTopologyLayer[];
  if (rawLayers === null) {
    layers = [...SUPPORTED_PHYSICAL_LAYERS];
  } else if (rawLayers.trim() === "") {
    layers = [];
  } else {
    layers = rawLayers
      .split(",")
      .map((s) => s.trim())
      .filter((s): s is PhysicalTopologyLayer =>
        (SUPPORTED_PHYSICAL_LAYERS as readonly string[]).includes(s),
      );
  }

  const rawGroup = params.get("topoGroup");
  const grouping: PhysicalTopologyGrouping =
    rawGroup && (VALID_GROUPINGS as readonly string[]).includes(rawGroup)
      ? (rawGroup as PhysicalTopologyGrouping)
      : "none";

  const rawView = params.get("topoView");
  const viewMode: PhysicalTopologyViewMode = rawView === "list" ? "list" : "graph";

  const rawLabels = params.get("topoLabels");
  const showLabels = rawLabels !== "0" && rawLabels !== "false";

  const rawDepth = Number(params.get("topoDepth"));
  const maxHops =
    rawDepth === 1 || rawDepth === 2 || rawDepth === 3
      ? rawDepth
      : PHYSICAL_TOPOLOGY_DEFAULT_MAX_HOPS;

  return { layers, grouping, viewMode, showLabels, maxHops };
}

export function applyPhysicalTopologyViewParams(
  prev: URLSearchParams,
  next: PhysicalTopologyViewState,
): URLSearchParams {
  const updated = new URLSearchParams(prev);
  const allLayersSelected =
    next.layers.length === SUPPORTED_PHYSICAL_LAYERS.length &&
    SUPPORTED_PHYSICAL_LAYERS.every((l) => next.layers.includes(l));
  if (allLayersSelected) {
    updated.delete("topoLayers");
  } else {
    updated.set("topoLayers", next.layers.join(","));
  }
  if (next.grouping === "none") updated.delete("topoGroup");
  else updated.set("topoGroup", next.grouping);

  if (next.viewMode === "graph") updated.delete("topoView");
  else updated.set("topoView", next.viewMode);

  if (next.showLabels) updated.delete("topoLabels");
  else updated.set("topoLabels", "0");

  if (next.maxHops === PHYSICAL_TOPOLOGY_DEFAULT_MAX_HOPS) updated.delete("topoDepth");
  else updated.set("topoDepth", String(next.maxHops));

  return updated;
}

export function filterPhysicalTopologyByLayers(
  graph: PhysicalTopologyGraph,
  activeLayers: readonly PhysicalTopologyLayer[],
): { nodes: PhysicalTopologyNode[]; edges: PhysicalTopologyEdge[] } {
  const layerSet = new Set(activeLayers);
  const visibleEdges = graph.edges.filter((edge) => layerSet.has(edge.layer));
  const referencedNodeIds = new Set<string>([graph.rootId]);
  for (const edge of visibleEdges) {
    referencedNodeIds.add(edge.sourceNodeId);
    referencedNodeIds.add(edge.targetNodeId);
  }
  const visibleNodes = graph.nodes.filter((node) => referencedNodeIds.has(node.id));
  return { nodes: visibleNodes, edges: visibleEdges };
}

