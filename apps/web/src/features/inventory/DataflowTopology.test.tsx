import { fireEvent, render, screen, within } from "@testing-library/react";
import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import DataflowTopology from "./DataflowTopology";
import { buildDataflowGraph, dataflowObjectKey, dataflowRelations } from "./dataflowVisualization";
import en from "@/shared/i18n/locales/en";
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

const canvasName = "Object neighborhood";
let viewportWidth = 1120;

beforeAll(() => {
  Object.defineProperty(HTMLElement.prototype, "clientWidth", {
    configurable: true,
    get(this: HTMLElement) { return this.getAttribute("aria-label") === canvasName ? viewportWidth : 0; },
  });
});

beforeEach(() => { viewportWidth = 1120; });

function show(flows: Dataflow[], options: { focus?: string; selectedEdgeKey?: string | null; selectedFlowId?: string; onFocus?: (key: string) => void; onEdgeSelect?: (key: string) => void } = {}) {
  const graph = buildDataflowGraph(flows);
  const relations = dataflowRelations(graph, options.focus ?? null, 0);
  const onFocus = options.onFocus ?? vi.fn();
  const onEdgeSelect = options.onEdgeSelect ?? vi.fn();
  const view = render(<DataflowTopology graph={graph} relations={relations} selectedEdgeKey={options.selectedEdgeKey ?? null} selectedFlowId={options.selectedFlowId} onFocus={onFocus} onEdgeSelect={onEdgeSelect} />);
  return { ...view, graph, relations, onFocus, onEdgeSelect };
}

const hub = endpoint("hub", "Hub");
const peer = endpoint("peer", "Peer");

describe("readable object neighbourhood", () => {
  it("draws named objects in direction lanes with clickable flow labels", () => {
    show([
      base("incoming", [endpoint("input", "Input")], [hub]),
      base("outgoing", [hub], [endpoint("output", "Output")]),
    ]);
    const canvas = screen.getByRole("region", { name: canvasName });
    expect(canvas.querySelector("marker")).not.toBeNull();
    expect(within(screen.getByLabelText(en.dataflows.incomingTitle)).getByText("Input")).toBeInTheDocument();
    expect(within(screen.getByLabelText(en.dataflows.outgoingTitle)).getByText("Output")).toBeInTheDocument();

    const chip = screen.getByRole("button", { name: "Hub → Output: 1 flows" });
    expect(within(chip).getByText("TCP")).toBeInTheDocument();
    expect(within(chip).getByText("443")).toBeInTheDocument();
    expect(within(chip).getByText(en.dataflows.statuses.active)).toBeInTheDocument();
  });

  it("shows every distinct traffic description in a mixed same-pair bucket", () => {
    show([
      base("tcp", [hub], [peer], { transport: "tcp", destination_ports: [443] }),
      base("udp", [hub], [peer], { transport: "udp", destination_ports: [53] }),
    ], { focus: dataflowObjectKey(hub) });
    const chip = screen.getByRole("button", { name: "Hub → Peer: 2 flows" });
    expect(within(chip).getByText("TCP")).toBeInTheDocument();
    expect(within(chip).getByText("443")).toBeInTheDocument();
    expect(within(chip).getByText("UDP")).toBeInTheDocument();
    expect(within(chip).getByText("53")).toBeInTheDocument();
    expect(within(chip).getByText(en.dataflows.statuses.active)).toBeInTheDocument();
  });

  it("recentres a neighbour and selects the directed edge from its label", () => {
    const { graph, onFocus, onEdgeSelect } = show([
      base("incoming", [endpoint("input", "Input")], [hub]),
      base("outgoing", [hub], [endpoint("output", "Output")]),
    ]);
    fireEvent.click(screen.getByRole("button", { name: "Highlight connections for Output" }));
    expect(onFocus).toHaveBeenCalledWith(dataflowObjectKey(endpoint("output", "Output")));

    fireEvent.click(screen.getByRole("button", { name: "Hub → Output: 1 flows" }));
    const expected = graph.edges.find(edge => edge.source === dataflowObjectKey(hub) && edge.destination === dataflowObjectKey(endpoint("output", "Output")));
    expect(onEdgeSelect).toHaveBeenCalledWith(expected?.key);
  });

  it("keeps reciprocal and internal links distinct", () => {
    show([
      base("first", [hub], [peer]),
      base("reverse", [peer], [hub]),
      base("parallel", [peer], [hub]),
      base("self", [hub], [hub]),
    ], { focus: dataflowObjectKey(hub) });
    expect(screen.getByRole("button", { name: "Peer → Hub: 2 flows" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Hub → Peer: 1 flows" })).toBeInTheDocument();
    const internal = screen.getByRole("button", { name: "Hub → Hub: 1 flows" });
    expect(internal).toBeInTheDocument();
    expect(screen.getByText(en.dataflows.internalFlow)).toBeInTheDocument();
  });

  it("marks the active edge and the inspected flow", () => {
    const flows = [base("incoming", [endpoint("input", "Input")], [hub]), base("outgoing", [hub], [endpoint("output", "Output")])];
    const outgoing = buildDataflowGraph(flows).edges.find(edge => edge.source === dataflowObjectKey(hub))!;
    show(flows, { selectedEdgeKey: outgoing.key, selectedFlowId: "outgoing" });
    const chip = screen.getByRole("button", { name: "Hub → Output: 1 flows" });
    expect(chip).toHaveAttribute("aria-pressed", "true");
    expect(chip).toHaveAttribute("aria-current", "true");
  });

  it("supports keyboard scrolling of the canvas", () => {
    show([base("flow", [endpoint("input", "Input")], [hub])]);
    const canvas = screen.getByRole("region", { name: canvasName });
    expect(canvas).toHaveAttribute("tabindex", "0");
    canvas.scrollLeft = 60;
    fireEvent.keyDown(canvas, { key: "ArrowRight" });
    expect(canvas.scrollLeft).toBe(120);
    fireEvent.keyDown(canvas, { key: "ArrowLeft" });
    expect(canvas.scrollLeft).toBe(60);
    canvas.scrollTop = 60;
    fireEvent.keyDown(canvas, { key: "ArrowDown" });
    expect(canvas.scrollTop).toBe(120);
  });

  it("measures reciprocal cards independently so a taller incoming card is not clipped", () => {
    const original = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollHeight");
    Object.defineProperty(HTMLElement.prototype, "scrollHeight", {
      configurable: true,
      get(this: HTMLElement) { return this.textContent?.includes("UDP") ? 200 : 44; },
    });
    try {
      show([
        base("in-tcp", [peer], [hub]),
        base("in-udp", [peer], [hub], { transport: "udp", destination_ports: [53] }),
        base("out", [hub], [peer]),
      ], { focus: dataflowObjectKey(hub) });
      const cards = screen.getAllByRole("button", { name: "Highlight connections for Peer" });
      expect(cards).toHaveLength(2);
      expect(cards[0]!.closest("foreignObject")).toHaveAttribute("height", "220");
      expect(cards[1]!.closest("foreignObject")).toHaveAttribute("height", "80");
    } finally {
      if (original) Object.defineProperty(HTMLElement.prototype, "scrollHeight", original);
      else delete (HTMLElement.prototype as { scrollHeight?: unknown }).scrollHeight;
    }
  });

  it("expands measured cards for long labels without clamping", () => {
    const longName = "A long human-readable endpoint name with words ".repeat(6) + "unbroken-identifier".repeat(6);
    const original = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollHeight");
    Object.defineProperty(HTMLElement.prototype, "scrollHeight", {
      configurable: true,
      get(this: HTMLElement) { return this.textContent?.includes(longName) ? 240 : 44; },
    });
    try {
      show([base("flow", [endpoint("input", longName)], [hub])]);
      const node = screen.getByRole("button", { name: `Highlight connections for ${longName}` });
      expect(node.closest("foreignObject")).toHaveAttribute("height", "260");
      const label = within(node).getByText(longName);
      expect(label).toHaveClass("text-sm");
      expect(label).not.toHaveClass("truncate");
    } finally {
      if (original) Object.defineProperty(HTMLElement.prototype, "scrollHeight", original);
      else delete (HTMLElement.prototype as { scrollHeight?: unknown }).scrollHeight;
    }
  });

  it("uses the stacked direction layout on a narrow canvas without scaling", () => {
    viewportWidth = 390;
    show([base("incoming", [peer], [hub]), base("outgoing", [hub], [peer]), base("self", [hub], [hub])], { focus: dataflowObjectKey(hub) });
    const canvas = screen.getByRole("region", { name: canvasName });
    expect(canvas.querySelector("foreignObject")).toBeNull();
    expect(canvas.querySelector("marker")).toBeNull();
    expect(within(canvas).getByRole("heading", { name: en.dataflows.incomingTitle })).toBeInTheDocument();
    expect(within(canvas).getByRole("heading", { name: en.dataflows.outgoingTitle })).toBeInTheDocument();
    expect(within(canvas).getByRole("button", { name: "Peer → Hub: 1 flows" })).toBeInTheDocument();
    expect(within(canvas).getByRole("button", { name: "Hub → Peer: 1 flows" })).toBeInTheDocument();
    const peerCard = within(canvas).getAllByRole("button", { name: "Highlight connections for Peer" })[0]!;
    expect(within(peerCard).getByText("Peer")).toHaveClass("text-sm");
  });
});
