import { fireEvent, render, screen, within } from "@testing-library/react";
import { MemoryRouter, useLocation, useNavigate } from "react-router";
import { describe, expect, it, vi } from "vitest";
import i18n from "i18next";
import DataflowExplorer from "./DataflowExplorer";
import { dataflowObjectKey } from "./dataflowVisualization";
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

const hub = endpoint("hub", "Hub");
const hubKey = dataflowObjectKey(hub);
const canvasName = "Object neighborhood";

function LocationProbe() {
  const location = useLocation();
  return <output aria-label="location">{location.pathname}{location.search}{location.hash}</output>;
}

function BackButton() {
  const navigate = useNavigate();
  return <button type="button" onClick={() => navigate(-1)}>Back</button>;
}

function show(flows: Dataflow[], options: { entry?: string; loading?: boolean; failed?: boolean; selected?: Dataflow; onRetry?: () => void; onSelect?: (flow: Dataflow, opener: HTMLElement) => void } = {}) {
  const onRetry = options.onRetry ?? vi.fn();
  const onSelect = options.onSelect ?? vi.fn();
  const view = render(<MemoryRouter initialEntries={[options.entry ?? "/inventory/dataflows?view=topology"]}>
    <DataflowExplorer flows={flows} loading={options.loading ?? false} failed={options.failed ?? false} onRetry={onRetry} selected={options.selected} onSelect={onSelect} />
    <LocationProbe />
    <BackButton />
  </MemoryRouter>);
  return view;
}

const directionFlows = [
  base("incoming", [endpoint("input", "Input")], [hub]),
  base("outgoing", [hub], [endpoint("output", "Output")]),
];

describe("dataflow explorer states", () => {
  it("shows loading, failure and empty states without the graph", () => {
    const loading = show(directionFlows, { loading: true });
    expect(screen.getByText(en.dataflows.overviewLoading)).toBeInTheDocument();
    expect(screen.queryByRole("region", { name: canvasName })).not.toBeInTheDocument();
    loading.unmount();

    const retry = vi.fn();
    show(directionFlows, { failed: true, onRetry: retry });
    fireEvent.click(screen.getByRole("button", { name: en.retry }));
    expect(retry).toHaveBeenCalledOnce();
    screen.getByRole("alert");
    screen.getByText(en.dataflows.loadFailed);
    screen.queryByRole("region", { name: canvasName });
    expect(screen.queryByRole("region", { name: canvasName })).not.toBeInTheDocument();

    show([]);
    expect(screen.getByText(en.dataflows.empty)).toBeInTheDocument();
  });
});

describe("dataflow explorer navigation", () => {
  it("renders the graph without a detail inspector or modal", () => {
    show(directionFlows);
    expect(screen.getByRole("region", { name: canvasName })).toBeInTheDocument();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Highlight connections for Hub" })).toHaveAttribute("aria-pressed", "true");
  });

  it("finds an object by name and keeps the focus in the URL", () => {
    show(directionFlows);
    const findObject = i18n.t("dataflows.explorerFindObject", { defaultValue: "Find object" });
    fireEvent.change(screen.getByRole("textbox", { name: findObject }), { target: { value: "Output" } });
    const results = screen.getByRole("list", { name: findObject });
    fireEvent.click(within(results).getByRole("button", { name: "Output · Device" }));

    expect(screen.getByRole("button", { name: "Highlight connections for Output" })).toHaveAttribute("aria-pressed", "true");
    const probe = screen.getByLabelText("location");
    expect(probe).toHaveTextContent(`node=${encodeURIComponent(dataflowObjectKey(endpoint("output", "Output")))}`);
  });

  it("restores the focused object from the URL and across browser back", () => {
    show(directionFlows, { entry: `/inventory/dataflows?view=topology&node=${encodeURIComponent(hubKey)}` });
    expect(screen.getByRole("button", { name: "Highlight connections for Hub" })).toHaveAttribute("aria-pressed", "true");

    fireEvent.click(screen.getByRole("button", { name: "Highlight connections for Input" }));
    expect(screen.getByRole("button", { name: "Highlight connections for Input" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByLabelText("location")).toHaveTextContent(`node=${encodeURIComponent(dataflowObjectKey(endpoint("input", "Input")))}`);

    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    expect(screen.getByRole("button", { name: "Highlight connections for Hub" })).toHaveAttribute("aria-pressed", "true");
  });

  it("keeps the URL fragment when the focused object changes and across browser back", () => {
    show(directionFlows, { entry: "/inventory/dataflows?view=topology#focus" });
    fireEvent.click(screen.getByRole("button", { name: "Highlight connections for Output" }));
    const probe = screen.getByLabelText("location");
    expect(probe).toHaveTextContent("view=topology");
    expect(probe).toHaveTextContent("node=");
    expect(probe).toHaveTextContent("#focus");

    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    expect(screen.getByRole("button", { name: "Highlight connections for Hub" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByLabelText("location")).toHaveTextContent("#focus");
  });

  it("shows eight of twelve search matches and says so", () => {
    const flows = Array.from({ length: 12 }, (_, index) => base(`flow-${index}`, [endpoint(`host-${index}`, `Host ${index}`)], [hub]));
    show(flows);
    fireEvent.change(screen.getByRole("textbox", { name: i18n.t("dataflows.explorerFindObject", { defaultValue: "Find object" }) }), { target: { value: "Host" } });
    const results = screen.getByRole("list", { name: i18n.t("dataflows.explorerFindObject", { defaultValue: "Find object" }) });
    expect(within(results).getAllByRole("button")).toHaveLength(8);
    expect(screen.getByText(i18n.t("dataflows.topologySearchMore", { shown: 8, total: 12 }))).toBeInTheDocument();
  });

  it("pages every neighbour with a truthful shown total", () => {
    const flows = Array.from({ length: 8 }, (_, index) => base(`flow-${index}`, [hub], [endpoint(`peer-${index}`, `Peer ${index}`)]));
    show(flows);
    expect(screen.getByText(i18n.t("dataflows.neighborhoodCountsCompact", { shown: 6, total: 8, count: 8 }))).toBeInTheDocument();
    const seen = new Set<string>();
    for (let page = 0; page < 2; page++) {
      for (const button of screen.getAllByRole("button", { name: /^Highlight connections for Peer / })) seen.add(button.getAttribute("aria-label")!);
      if (page === 0) fireEvent.click(screen.getByRole("button", { name: en.dataflows.nextNeighbors }));
    }
    expect(seen.size).toBe(8);
    expect(screen.getByText(i18n.t("dataflows.neighborhoodCountsCompact", { shown: 2, total: 8, count: 8 }))).toBeInTheDocument();
    expect(screen.getByText("2 / 2")).toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: /^Inspect flow-/ })).toHaveLength(8);
  });
});

describe("edge and flow selection", () => {
  it("scopes the flow list to the selected directed edge and opens a flow", () => {
    const flows = [
      base("first", [hub], [endpoint("peer", "Peer")]),
      base("second", [hub], [endpoint("peer", "Peer")]),
      base("reverse", [endpoint("peer", "Peer")], [hub]),
    ];
    const onSelect = vi.fn<(flow: Dataflow, opener: HTMLElement) => void>();
    show(flows, { onSelect });
    fireEvent.click(screen.getByRole("button", { name: "Hub → Peer: 2 flows" }));
    const drilldown = screen.getByRole("region", { name: en.dataflows.bucketTitle });
    expect(within(drilldown).getByText(i18n.t("dataflows.bucketCount", { count: 2, total: 2 }))).toBeInTheDocument();
    expect(within(drilldown).getAllByRole("button", { name: /^Inspect / })).toHaveLength(2);
    expect(within(drilldown).queryByRole("button", { name: "Inspect reverse" })).not.toBeInTheDocument();

    fireEvent.click(within(drilldown).getByRole("button", { name: "Inspect second" }));
    expect(onSelect).toHaveBeenCalledOnce();
    expect(onSelect.mock.calls[0]?.[0]).toMatchObject({ id: "second" });
    expect(onSelect.mock.calls[0]?.[1]).toBeInstanceOf(HTMLElement);
  });

  it("synchronizes the open flow with its object and row", () => {
    const flows = [base("first", [hub], [endpoint("peer", "Peer")]), base("second", [endpoint("peer", "Peer")], [hub])];
    show(flows, { selected: flows[1]!, entry: "/inventory/dataflows?view=topology&flow=second" });
    expect(screen.getByRole("button", { name: "Highlight connections for Peer" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("button", { name: "Inspect second" })).toHaveAttribute("aria-current", "true");
    expect(screen.getByRole("button", { name: "Inspect first" })).not.toHaveAttribute("aria-current");
  });
});
