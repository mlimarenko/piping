import { describe, expect, it } from "vitest";
import { buildDataflowGraph, dataflowObjectKey, dataflowRelations, layoutDataflowTopology, MIN_NODE_HEIGHT, NEIGHBOR_PAGE_SIZE, type DataflowRelations } from "./dataflowVisualization";
import type { Dataflow, DataflowEndpointResponse } from "./dataflows-api";

const endpoint = (object_id: string, label: string, change: Partial<DataflowEndpointResponse> = {}): DataflowEndpointResponse => ({
  object_type: "dcim.device", object_id, label, address_mode: "default", ipaddresses: [], ...change,
});

const base = (id: string, sources: DataflowEndpointResponse[], destinations: DataflowEndpointResponse[], change: Partial<Dataflow> = {}): Dataflow => ({
  id, name: id, description: "", status: "active", effective_status: "active", blocked_by_group_id: null,
  transport: "tcp", destination_ports: [443], source_ports: null, icmp_types: null, allow_cross_vrf: false,
  sources, destinations, application_id: null, group_id: null, comments: "", owner_id: null, tenant_id: null,
  tags: [], inherited_tags: [], effective_tags: [], custom_field_data: {}, ...change,
});

describe("object-identity graph", () => {
  it("keeps one node per object when flows reach it through different address selectors", () => {
    const flows = [
      base("f1", [endpoint("host-1", "Host", { address_mode: "selected", ipaddresses: ["ip-2", "ip-1"] })], [endpoint("host-2", "Database")]),
      base("f2", [endpoint("host-1", "Host", { address_mode: "all" })], [endpoint("host-2", "Database", { address_mode: "selected", ipaddresses: ["ip-9"] })]),
    ];
    const graph = buildDataflowGraph(flows);
    expect(graph.nodes).toHaveLength(2);
    expect(graph.nodes.map(node => node.key)).toContain(dataflowObjectKey(flows[0]!.sources[0]!));
    expect(graph.nodes.find(node => node.endpoint.object_id === "host-1")?.endpoint.label).toBe("Host");
    expect(graph.edges).toHaveLength(1);
    expect(graph.edges[0]!.flows.map(flow => flow.id)).toEqual(["f1", "f2"]);
    expect(graph.edges[0]!.flows[0]!.sources[0]!.address_mode).toBe("selected");
  });

  it("never merges distinct objects that share a type and label", () => {
    const flows = Array.from({ length: 186 }, (_, index) => base(
      `flow-${index}`,
      [endpoint(`host-${index}`, "Shared host")],
      [endpoint("database", "Database")],
    ));
    const graph = buildDataflowGraph(flows);
    expect(graph.nodes).toHaveLength(187);
    expect(graph.edges).toHaveLength(186);
    expect(new Set(graph.nodes.map(node => node.key)).size).toBe(187);
  });

  it("keeps tag scopes apart and internet or any-object endpoints as single nodes", () => {
    const flows = [
      base("device-tag", [endpoint("tag-1", "Role", { object_type: "extras.tag", tag_object_type: "dcim.device" })], [endpoint("any", "Any", { object_type: "all", object_id: null })]),
      base("vm-tag", [endpoint("tag-1", "Role", { object_type: "extras.tag", tag_object_type: "virtualization.virtualmachine" })], [endpoint("web", "Internet", { object_type: "internet", object_id: null })]),
      base("duplicate-internet", [endpoint("tag-1", "Role", { object_type: "extras.tag", tag_object_type: "dcim.device" })], [endpoint("web", "Internet", { object_type: "internet", object_id: null })]),
    ];
    const graph = buildDataflowGraph(flows);
    const types = graph.nodes.map(node => node.endpoint.object_type).sort();
    expect(types).toEqual(["all", "extras.tag", "extras.tag", "internet"]);
    expect(graph.nodes.filter(node => node.endpoint.object_type === "internet")).toHaveLength(1);
  });

  it("materializes every source and destination pair while counting a flow once per pair", () => {
    const graph = buildDataflowGraph([base(
      "fan-out",
      [endpoint("s1", "Source 1"), endpoint("s2", "Source 2")],
      [endpoint("d1", "Destination 1"), endpoint("d2", "Destination 2")],
    )]);
    expect(graph.nodes).toHaveLength(4);
    expect(graph.edges).toHaveLength(4);
    expect(graph.edges.every(edge => edge.flows.length === 1)).toBe(true);
  });

  it("keeps every original flow in a bucket exactly once", () => {
    const flows = Array.from({ length: 1000 }, (_, index) => base(
      `flow-${index}`,
      [endpoint("hub", "Hub")],
      [endpoint("database", "Database")],
      { destination_ports: Array.from({ length: 256 }, (_, port) => 10000 + port) },
    ));
    const before = JSON.stringify(flows);
    const graph = buildDataflowGraph(flows);
    expect(graph.edges).toHaveLength(1);
    expect(graph.edges[0]!.flows).toHaveLength(1000);
    expect(new Set(graph.edges[0]!.flows.map(flow => flow.id)).size).toBe(1000);
    expect(JSON.stringify(flows)).toBe(before);
  });
});

describe("selected-object relations", () => {
  const hub = endpoint("hub", "Hub");
  const peers = Array.from({ length: 18 }, (_, index) => endpoint(`peer-${index}`, `Peer ${index}`));

  it("pages unique neighbours with truthful totals and keeps all incident flows", () => {
    const flows = peers.map((peer, index) => base(`flow-${index}`, [hub], [peer]));
    const graph = buildDataflowGraph(flows);
    const first = dataflowRelations(graph, dataflowObjectKey(hub), 0);
    expect(first.neighbors).toBe(18);
    expect(first.shownNeighbors).toBe(NEIGHBOR_PAGE_SIZE);
    expect(first.outgoing).toHaveLength(NEIGHBOR_PAGE_SIZE);
    expect(first.pages).toBe(3);
    expect(first.incidentFlows).toHaveLength(18);
    expect(first.outgoing.map(item => item.node.endpoint.label)).toEqual(["Peer 0", "Peer 1", "Peer 10", "Peer 11", "Peer 12", "Peer 13"]);

    const reached = new Set<string>();
    for (let page = 0; page < first.pages; page++) {
      const current = dataflowRelations(graph, dataflowObjectKey(hub), page);
      expect(current.incidentFlows).toHaveLength(18);
      expect(current.shownNeighbors).toBeLessThanOrEqual(NEIGHBOR_PAGE_SIZE);
      for (const item of current.outgoing) reached.add(item.node.key);
    }
    expect(reached.size).toBe(18);
    expect(dataflowRelations(graph, dataflowObjectKey(hub), 99).page).toBe(2);
  });

  it("keeps reciprocal directions distinct while counting the neighbour once", () => {
    const flows = [
      base("first", [hub], [peers[0]!]),
      base("reverse", [peers[0]!], [hub]),
      base("parallel", [peers[0]!], [hub]),
      base("self", [hub], [hub]),
    ];
    const relations = dataflowRelations(buildDataflowGraph(flows), dataflowObjectKey(hub), 0);
    expect(relations.neighbors).toBe(1);
    expect(relations.incoming).toHaveLength(1);
    expect(relations.outgoing).toHaveLength(1);
    expect(relations.incoming[0]!.edge.flows.map(flow => flow.id)).toEqual(["parallel", "reverse"]);
    expect(relations.outgoing[0]!.edge.flows.map(flow => flow.id)).toEqual(["first"]);
    expect(relations.selfEdges.flatMap(edge => edge.flows).map(flow => flow.id)).toEqual(["self"]);
    expect(relations.incidentFlows.map(flow => flow.id)).toEqual(["first", "parallel", "reverse", "self"]);
  });

  it("centres the most connected object with a deterministic tie-break", () => {
    const alpha = endpoint("alpha", "Alpha");
    const zulu = endpoint("zulu", "Zulu");
    const flows = [
      ...Array.from({ length: 4 }, (_, index) => base(`a-${index}`, [alpha], [endpoint(`leaf-a-${index}`, `Leaf A ${index}`)])),
      ...Array.from({ length: 4 }, (_, index) => base(`z-${index}`, [zulu], [endpoint(`leaf-z-${index}`, `Leaf Z ${index}`)])),
      base("small", [endpoint("small", "Small")], [endpoint("tiny", "Tiny")]),
    ];
    const graph = buildDataflowGraph(flows);
    expect(dataflowRelations(graph, null, 0).center?.endpoint.label).toBe("Alpha");
    expect(dataflowRelations(graph, "missing", 0).center?.endpoint.label).toBe("Alpha");
  });
});

describe("readable lane geometry", () => {
  const hub = endpoint("hub", "Hub");
  const reciprocal = (count: number) => {
    const peers = Array.from({ length: count }, (_, index) => endpoint(`peer-${index}`, `Peer ${index}`));
    const flows = peers.flatMap((peer, index) => [
      base(`in-${index}`, [peer], [hub]),
      base(`out-${index}`, [hub], [peer]),
    ]);
    return dataflowRelations(buildDataflowGraph(flows), dataflowObjectKey(hub), 0);
  };
  const sized = (relations: DataflowRelations, height: number | ((key: string) => number)) => {
    const keys = [...relations.incoming, ...relations.outgoing].map(item => item.key);
    if (relations.center) keys.push(relations.center.key);
    return new Map(keys.map(key => [key, typeof height === "number" ? height : height(key)]));
  };

  it("fits six readable rows into a desktop canvas", () => {
    const relations = reciprocal(NEIGHBOR_PAGE_SIZE);
    const layout = layoutDataflowTopology(relations, 1129, sized(relations, MIN_NODE_HEIGHT));
    expect(layout.mode).toBe("lanes");
    expect(layout.incoming).toHaveLength(NEIGHBOR_PAGE_SIZE);
    expect(layout.outgoing).toHaveLength(NEIGHBOR_PAGE_SIZE);
    expect(layout.height).toBeLessThanOrEqual(640);
    expect(layout.width).toBe(1129);
    expect(layout.center?.x).toBe(1129 / 2);
  });

  it("widens lane cards and caps the inter-lane gaps", () => {
    const relations = reciprocal(2);
    const heights = sized(relations, 96);
    const cases: [number, number][] = [[700, 200], [774, 200], [1146, 307], [1609, 440]];
    for (const [width, nodeWidth] of cases) {
      const layout = layoutDataflowTopology(relations, width, heights);
      expect(layout.mode).toBe("lanes");
      expect(layout.nodeWidth).toBe(nodeWidth);
      const card = layout.incoming[0]!;
      expect(card.x - card.width / 2).toBeGreaterThanOrEqual(16);
      expect(layout.center!.x - card.x - card.width).toBeLessThanOrEqual(96);
    }
  });

  it("does not reserve a blank lane for a direction without connections", () => {
    const peer = endpoint("peer", "Peer");
    const graph = buildDataflowGraph([base("out", [hub], [peer])]);
    const outgoing = layoutDataflowTopology(dataflowRelations(graph, dataflowObjectKey(hub), 0), 1146);
    expect(outgoing.center!.x).toBeLessThan(outgoing.width / 2);
    expect(outgoing.outgoing[0]!.x).toBeGreaterThan(outgoing.width / 2);
    expect(outgoing.nodeWidth).toBeGreaterThan(400);
    const incoming = layoutDataflowTopology(dataflowRelations(graph, dataflowObjectKey(peer), 0), 1146);
    expect(incoming.center!.x).toBeGreaterThan(incoming.width / 2);
    expect(incoming.incoming[0]!.x).toBeLessThan(incoming.width / 2);
  });

  it("keeps every card inside the canvas and off its neighbours", () => {
    for (const width of [700, 774, 1129, 1609]) {
      const relations = reciprocal(4);
      const layout = layoutDataflowTopology(relations, width, sized(relations, 96));
      const items = [...layout.incoming, ...layout.outgoing];
      expect(items).toHaveLength(8);
      for (const item of items) {
        expect(item.x - item.width / 2).toBeGreaterThanOrEqual(0);
        expect(item.x + item.width / 2).toBeLessThanOrEqual(layout.width);
        expect(item.y - item.height / 2).toBeGreaterThanOrEqual(0);
        expect(item.y + item.height / 2).toBeLessThanOrEqual(layout.height);
        for (const other of items) if (other !== item) {
          expect(Math.abs(item.x - other.x) >= item.width || Math.abs(item.y - other.y) >= item.height).toBe(true);
        }
      }
    }
  });

  it("separates incoming and outgoing lanes and points arrows at the correct edges", () => {
    const relations = reciprocal(2);
    const layout = layoutDataflowTopology(relations, 1129, sized(relations, 96));
    const center = layout.center!;
    expect(layout.incoming.every(item => item.x < center.x)).toBe(true);
    expect(layout.outgoing.every(item => item.x > center.x)).toBe(true);
    expect(layout.headers.incoming.x).toBeLessThan(layout.headers.outgoing.x);
    expect(layout.incoming[0]!.path.endsWith(`${center.x - center.width / 2} ${center.y}`)).toBe(true);
    expect(layout.outgoing[0]!.path.startsWith(`M ${center.x + center.width / 2} ${center.y}`)).toBe(true);
    expect(layout.outgoing[0]!.path.endsWith(`${layout.outgoing[0]!.x - layout.nodeWidth / 2} ${layout.outgoing[0]!.y}`)).toBe(true);
  });

  it("sizes each card and the centre independently and routes arrows to their centres", () => {
    const relations = reciprocal(2);
    const firstKey = relations.incoming[0]!.key;
    const heights = sized(relations, key => key === relations.center!.key ? 200 : key === firstKey ? 120 : 80);
    const layout = layoutDataflowTopology(relations, 1129, heights);
    const center = layout.center!;
    expect(center.height).toBe(200);
    expect(layout.incoming[0]!.neighbor.node.key).toBe(layout.outgoing[0]!.neighbor.node.key);
    expect(layout.incoming[0]!.height).toBe(120);
    expect(layout.outgoing[0]!.height).toBe(80);
    expect(layout.incoming[1]!.height).toBe(80);
    expect(layout.incoming[1]!.y - layout.incoming[0]!.y).toBe(116);
    expect(layout.incoming[0]!.path.endsWith(`${center.x - center.width / 2} ${center.y}`)).toBe(true);
    expect(layout.outgoing[0]!.path.startsWith(`M ${center.x + center.width / 2} ${center.y}`)).toBe(true);
    expect(layout.height).toBeGreaterThanOrEqual(center.y + center.height / 2);
  });

  it("keeps long measured cards on separate rows", () => {
    const relations = reciprocal(4);
    const layout = layoutDataflowTopology(relations, 1609, sized(relations, 264));
    expect(layout.incoming.every(item => item.height === 264)).toBe(true);
    for (let index = 0; index < layout.incoming.length; index++) for (const other of layout.incoming.slice(index + 1)) {
      expect(Math.abs(layout.incoming[index]!.y - other.y)).toBeGreaterThanOrEqual(264);
    }
  });

  it("switches to a readable stacked column below the lane threshold", () => {
    const relations = reciprocal(4);
    const layout = layoutDataflowTopology(relations, 699, sized(relations, 96));
    expect(layout.mode).toBe("stack");
    expect(layout.nodeWidth).toBeGreaterThanOrEqual(200);
    expect(layout.nodeWidth).toBeLessThanOrEqual(360);
    expect(layout.incoming).toHaveLength(0);
    expect(layout.center).toBeNull();
    const threshold = reciprocal(1);
    expect(layoutDataflowTopology(threshold, 700, sized(threshold, 96)).mode).toBe("lanes");
  });
});
