import { fireEvent, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { render } from "@/test/pageChrome";
import { AllPermissions } from "@/test/permissions";
import type * as inventoryApi from "@/features/inventory/api";
import CircuitTraceSection from "./CircuitTraceSection";

const mocks = vi.hoisted(() => ({
  listResources: vi.fn(),
  traceCablingEndpoint: vi.fn(),
}));

vi.mock("@/features/inventory/api", async (original) => ({
  ...await original<typeof inventoryApi>(),
  listResources: mocks.listResources,
  traceCablingEndpoint: mocks.traceCablingEndpoint,
}));

function mountTrace() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <AllPermissions>
      <MemoryRouter initialEntries={["/inventory/resources/Circuits/ckt-1"]}>
        <QueryClientProvider client={client}>
          <CircuitTraceSection
            kind="circuit"
            resource={{ id: "ckt-1", name: "CID-1001", type: "Circuits" }}
          />
        </QueryClientProvider>
      </MemoryRouter>
    </AllPermissions>,
  );
}

describe("CircuitTraceSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.listResources.mockResolvedValue({
      total: 1,
      limit: 200,
      offset: 0,
      items: [
        { id: "ct-a", name: "Term A", type: "Circuit Terminations", circuitId: "ckt-1", termSide: "A" },
      ],
    });
  });

  it("renders multi-segment trace, hides redacted segment names, surfaces cycle/incomplete issues, and switches to accessible list", async () => {
    mocks.traceCablingEndpoint.mockResolvedValue({
      generated_at: "2026-11-22T00:00:00Z",
      state: "incomplete",
      start: { kind: "circuit-termination", id: "ct-a", label: "CID-1001 (A)" },
      related_links: [],
      summary: { hop_count: 2, cable_count: 1, issue_count: 1 },
      segments: [
        {
          index: 0,
          traversal: "cable",
          from: { kind: "circuit-termination", id: "ct-a", label: "CID-1001 (A)" },
          to: { kind: "front-port", id: "fp-1", label: null },
          cable: { id: "cab-1", label: "CAB-01", status: "connected" },
          note: null,
        },
        {
          index: 1,
          traversal: "cable",
          from: { kind: "front-port", id: "fp-1", label: null },
          to: null,
          cable: null,
          note: "Missing rear port link",
        },
      ],
      issues: [
        {
          code: "cycle_detected",
          endpoint: null,
          message: "Loop detected on intermediate segment",
        },
      ],
    });

    mountTrace();

    expect(await screen.findByTestId("circuit-trace-chain")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "CID-1001 (A)" })).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "CAB-01" })).toBeInTheDocument();
    expect(screen.getAllByTestId("circuit-trace-hidden-segment").length).toBeGreaterThanOrEqual(1);
    expect(screen.getByRole("alert")).toHaveTextContent("cycle_detected");

    // Switch to accessible ordered list backed by the exact same trace result
    fireEvent.click(screen.getByRole("button", { name: en.inventory.circuitTrace.viewList }));
    expect(await screen.findByTestId("circuit-trace-list")).toBeInTheDocument();
    expect(screen.getByText("Missing rear port link")).toBeInTheDocument();
  });
});
