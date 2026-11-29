import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import PhysicalTopologySection from "./PhysicalTopologySection";
import {
  applyPhysicalTopologyViewParams,
  buildPhysicalNeighborhood,
  parsePhysicalTopologyViewParams,
} from "./physicalTopology";

const mocks = vi.hoisted(() => ({
  listCablingEndpoints: vi.fn(),
  traceCablingEndpoint: vi.fn(),
}));

vi.mock("../../api", () => ({
  listCablingEndpoints: mocks.listCablingEndpoints,
  traceCablingEndpoint: mocks.traceCablingEndpoint,
}));

function renderSection() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <PhysicalTopologySection
          resource={{
            id: "dev-1",
            name: "core-sw-01",
            type: "device",
            site: "MSK-1",
            parentName: "Hall A",
            rackName: "R01",
          }}
        />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

beforeEach(async () => {
  vi.clearAllMocks();
  await i18n.changeLanguage("en");
});

describe("PhysicalTopologySection (PIP-428)", () => {
  it("renders bounded physical neighborhood with provenance, caps warning, and clickable edge detail", async () => {
    mocks.listCablingEndpoints.mockResolvedValue({
      items: [
        {
          endpoint: { id: "if-1", kind: "interface", label: "xe-0/0/0" },
          parent: { entity: "devices", id: "dev-1", label: "core-sw-01" },
          location: {
            site: { entity: "sites", id: "s-1", label: "MSK-1" },
            location: { entity: "locations", id: "l-1", label: "Hall A" },
            rack: { entity: "racks", id: "r-2", label: "R02" },
          },
          link_state: "cabled",
          trace_state: "complete",
          cable: { id: "cab-1", label: "CBL-001", status: "connected" },
          related_links: [],
        },
        {
          endpoint: { id: "if-2", kind: "interface", label: "xe-0/0/1" },
          parent: { entity: "devices", id: "dev-1", label: "core-sw-01" },
          location: {
            site: { entity: "sites", id: "s-1", label: "MSK-1" },
          },
          link_state: "cabled",
          trace_state: "complete",
          cable: { id: "cab-2", label: "CBL-CIRCUIT", status: "connected" },
          related_links: [],
        },
      ],
      total: 120,
      limit: 100,
      offset: 0,
    });

    mocks.traceCablingEndpoint.mockImplementation((endpoint: { id: string }) => {
      if (endpoint.id === "if-1") {
        return Promise.resolve({
          start: { id: "if-1", kind: "interface", label: "xe-0/0/0" },
          state: "complete",
          summary: { hop_count: 1, cable_count: 1, issue_count: 0 },
          segments: [
            {
              index: 0,
              traversal: "cable",
              from: { id: "if-1", kind: "interface", label: "xe-0/0/0" },
              to: { id: "if-peer", kind: "interface", label: "et-0/0/1" },
              cable: { id: "cab-1", label: "CBL-001", status: "connected" },
            },
          ],
          issues: [],
          related_links: [{ entity: "devices", id: "dev-2", label: "dist-sw-02" }],
          generated_at: "2026-11-22T00:00:00Z",
        });
      }
      return Promise.resolve({
        start: { id: "if-2", kind: "interface", label: "xe-0/0/1" },
        state: "complete",
        summary: { hop_count: 1, cable_count: 1, issue_count: 0 },
        segments: [
          {
            index: 0,
            traversal: "cable",
            from: { id: "if-2", kind: "interface", label: "xe-0/0/1" },
            to: { id: "ct-1", kind: "circuit-termination", label: "Term A" },
            cable: { id: "cab-2", label: "CBL-CIRCUIT", status: "connected" },
          },
        ],
        issues: [],
        related_links: [{ entity: "circuits", id: "ckt-1", label: "CKT-ISP-1" }],
        generated_at: "2026-11-22T00:00:00Z",
      });
    });

    renderSection();

    await waitFor(() => {
      expect(screen.getByTestId("physical-topology-svg")).toBeInTheDocument();
    });
    expect(screen.getByTestId("physical-topology-provenance")).toHaveTextContent(
      "Inventory cables & circuits",
    );
    expect(screen.getByTestId("physical-topology-partial-alert")).toBeInTheDocument();
    expect(screen.getByText("dist-sw-02")).toBeInTheDocument();
    expect(screen.getByText("CKT-ISP-1")).toBeInTheDocument();

    // Clicking an edge reveals termination/cable detail with direct links.
    const edge = screen.getByTestId("physical-topology-edge-if-1::device:dev-2::cab-1");
    fireEvent.click(edge);
    const detail = screen.getByTestId("physical-topology-edge-detail");
    expect(detail).toHaveTextContent("xe-0/0/0");
    expect(detail).toHaveTextContent("et-0/0/1");
    expect(screen.getByRole("link", { name: "Open cable" })).toHaveAttribute(
      "href",
      expect.stringContaining("cab-1"),
    );
  });

  it("handles parallel edges, self-loops, and missing endpoints deterministically", () => {
    const graph = buildPhysicalNeighborhood({
      rootDevice: { id: "dev-1", name: "core-sw-01" },
      endpoints: [
        {
          endpoint: { id: "if-a", kind: "interface", label: "eth0" },
          location: {},
          link_state: "cabled",
          related_links: [],
        },
        {
          endpoint: { id: "if-b", kind: "interface", label: "eth1" },
          location: {},
          link_state: "cabled",
          related_links: [],
        },
        {
          endpoint: { id: "if-open", kind: "interface", label: "eth2" },
          location: {},
          link_state: "cabled",
          related_links: [],
        },
      ],
      totalEndpoints: 3,
      tracesByEndpointId: new Map([
        [
          "if-a",
          {
            start: { id: "if-a", kind: "interface", label: "eth0" },
            state: "complete",
            summary: { hop_count: 1, cable_count: 1, issue_count: 0 },
            segments: [
              {
                index: 0,
                traversal: "cable",
                from: { id: "if-a", kind: "interface", label: "eth0" },
                to: { id: "if-b", kind: "interface", label: "eth1" },
                cable: { id: "cab-loop", label: "LOOP-1" },
              },
            ],
            issues: [],
            related_links: [],
            generated_at: "2026-11-22T00:00:00Z",
          },
        ],
        [
          "if-open",
          {
            start: { id: "if-open", kind: "interface", label: "eth2" },
            state: "incomplete",
            summary: { hop_count: 1, cable_count: 1, issue_count: 1 },
            segments: [
              {
                index: 0,
                traversal: "cable",
                from: { id: "if-open", kind: "interface", label: "eth2" },
                to: null,
                cable: { id: "cab-open", label: "OPEN-1" },
              },
            ],
            issues: [{ code: "open-end", message: "Open end" }],
            related_links: [],
            generated_at: "2026-11-22T00:00:00Z",
          },
        ],
      ]),
    });

    const loopEdge = graph.edges.find((e) => e.sourceEndpoint.id === "if-a");
    expect(loopEdge?.isLoop).toBe(true);
    const openEdge = graph.edges.find((e) => e.sourceEndpoint.id === "if-open");
    expect(openEdge?.isMissingEndpoint).toBe(true);
    expect(graph.caps.tracesCapped).toBe(true);
    expect(graph.caps.partial).toBe(true);
  });

  it("supports layer toggles, site/rack grouping, legend, accessible list, and URL view contract (PIP-429)", async () => {
    mocks.listCablingEndpoints.mockResolvedValue({
      items: [
        {
          endpoint: { id: "if-1", kind: "interface", label: "xe-0/0/0" },
          parent: { entity: "devices", id: "dev-1", label: "core-sw-01" },
          location: {
            site: { entity: "sites", id: "s-1", label: "MSK-1" },
            rack: { entity: "racks", id: "r-2", label: "R02" },
          },
          link_state: "cabled",
          trace_state: "complete",
          cable: { id: "cab-1", label: "CBL-001", status: "connected" },
          related_links: [],
        },
        {
          endpoint: { id: "if-2", kind: "interface", label: "xe-0/0/1" },
          parent: { entity: "devices", id: "dev-1", label: "core-sw-01" },
          location: {
            site: { entity: "sites", id: "s-2", label: "SPB-1" },
          },
          link_state: "cabled",
          trace_state: "complete",
          cable: { id: "cab-2", label: "CBL-CIRCUIT", status: "connected" },
          related_links: [],
        },
      ],
      total: 2,
      limit: 100,
      offset: 0,
    });
    mocks.traceCablingEndpoint.mockImplementation((endpoint: { id: string }) => {
      if (endpoint.id === "if-1") {
        return Promise.resolve({
          start: { id: "if-1", kind: "interface", label: "xe-0/0/0" },
          state: "complete",
          summary: { hop_count: 1, cable_count: 1, issue_count: 0 },
          segments: [
            {
              index: 0,
              traversal: "cable",
              from: { id: "if-1", kind: "interface", label: "xe-0/0/0" },
              to: { id: "if-peer", kind: "interface", label: "et-0/0/1" },
              cable: { id: "cab-1", label: "CBL-001", status: "connected" },
            },
          ],
          issues: [],
          related_links: [{ entity: "devices", id: "dev-2", label: "dist-sw-02" }],
          generated_at: "2026-11-22T00:00:00Z",
        });
      }
      return Promise.resolve({
        start: { id: "if-2", kind: "interface", label: "xe-0/0/1" },
        state: "complete",
        summary: { hop_count: 1, cable_count: 1, issue_count: 0 },
        segments: [
          {
            index: 0,
            traversal: "cable",
            from: { id: "if-2", kind: "interface", label: "xe-0/0/1" },
            to: { id: "ct-1", kind: "circuit-termination", label: "Term A" },
            cable: { id: "cab-2", label: "CBL-CIRCUIT", status: "connected" },
          },
        ],
        issues: [],
        related_links: [{ entity: "circuits", id: "ckt-1", label: "CKT-ISP-1" }],
        generated_at: "2026-11-22T00:00:00Z",
      });
    });

    renderSection();
    await waitFor(() => {
      expect(screen.getByTestId("physical-topology-svg")).toBeInTheDocument();
    });
    expect(screen.getByTestId("physical-topology-legend")).toBeInTheDocument();

    // Group by site without changing membership.
    fireEvent.change(screen.getByTestId("physical-topology-grouping"), {
      target: { value: "site" },
    });
    expect(screen.getByTestId("physical-topology-group-MSK-1")).toBeInTheDocument();
    expect(screen.getByTestId("physical-topology-group-SPB-1")).toBeInTheDocument();
    expect(screen.getByTestId("physical-topology-counts")).toHaveTextContent("3 node(s) · 2 link(s)");

    // Hide circuit layer without deleting the relation, then restore it.
    fireEvent.click(screen.getByTestId("physical-topology-layer-circuit"));
    expect(screen.getByTestId("physical-topology-counts")).toHaveTextContent("2 node(s) · 1 link(s)");
    fireEvent.click(screen.getByTestId("physical-topology-layer-circuit"));
    expect(screen.getByTestId("physical-topology-counts")).toHaveTextContent("3 node(s) · 2 link(s)");

    // Switch to accessible list alternative.
    fireEvent.click(screen.getByTestId("physical-topology-view-list"));
    const list = screen.getByTestId("physical-topology-list");
    expect(list).toHaveTextContent("dist-sw-02");
    expect(list).toHaveTextContent("CKT-ISP-1");

    // URL view contract round-trip.
    const serialized = applyPhysicalTopologyViewParams(new URLSearchParams(), {
      layers: ["cable", "circuit"],
      grouping: "rack",
      viewMode: "list",
      showLabels: false,
      maxHops: 3,
    });
    expect(parsePhysicalTopologyViewParams(serialized)).toEqual({
      layers: ["cable", "circuit"],
      grouping: "rack",
      viewMode: "list",
      showLabels: false,
      maxHops: 3,
    });
  });
});
