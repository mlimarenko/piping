import { fireEvent, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { render } from "@/test/pageChrome";
import { AllPermissions } from "@/test/permissions";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import type * as inventoryApi from "@/features/inventory/api";
import PowerUtilizationSection from "./PowerUtilizationSection";

const DENY_ALL: PermissionsValue = {
  roles: [],
  isAdmin: false,
  userId: "test-deny",
  scopeKey: "test:deny",
  can: () => false,
  canAny: () => false,
  hasRole: () => false,
};

const mocks = vi.hoisted(() => ({
  listRackPowerFeeds: vi.fn(),
  listRackDevices: vi.fn(),
  listPowerPortsForDevices: vi.fn(),
  listPowerOutletsForDevices: vi.fn(),
}));

vi.mock("@/features/inventory/api", async (original) => ({
  ...await original<typeof inventoryApi>(),
  listRackPowerFeeds: mocks.listRackPowerFeeds,
  listRackDevices: mocks.listRackDevices,
  listPowerPortsForDevices: mocks.listPowerPortsForDevices,
  listPowerOutletsForDevices: mocks.listPowerOutletsForDevices,
}));

function mountRack(readable = true) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const content = (
    <MemoryRouter initialEntries={["/inventory/resources/Racks/rack-1"]}>
      <QueryClientProvider client={client}>
        <PowerUtilizationSection
          kind="rack"
          resource={{ id: "rack-1", name: "R-101", type: "Racks" }}
          raw={{ id: "rack-1", name: "R-101" }}
        />
      </QueryClientProvider>
    </MemoryRouter>
  );
  return render(
    readable ? (
      <AllPermissions>{content}</AllPermissions>
    ) : (
      <PermissionsContext.Provider value={DENY_ALL}>{content}</PermissionsContext.Provider>
    ),
  );
}

describe("PowerUtilizationSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.listRackPowerFeeds.mockResolvedValue([
      {
        id: "feed-a",
        name: "Feed A",
        type: "Power Feeds",
        rackType: "primary",
        supply: "ac",
        phase: "single-phase",
        voltage: "230",
        amperage: "16",
        maxUtilization: "80",
        availablePower: "2000",
        rackId: "rack-1",
      },
      {
        id: "feed-b",
        name: "Feed B",
        type: "Power Feeds",
        rackType: "redundant",
        supply: "ac",
        phase: "single-phase",
        voltage: "230",
        amperage: "16",
        maxUtilization: "80",
        availablePower: "2000",
        rackId: "rack-1",
      },
    ]);
    mocks.listRackDevices.mockResolvedValue([{ id: "dev-1", name: "core-sw-1" }]);
    mocks.listPowerPortsForDevices.mockResolvedValue([
      { id: "pp-1", deviceId: "dev-1", name: "PSU 1", allocatedDraw: "1400", maximumDraw: "2200" },
    ]);
    mocks.listPowerOutletsForDevices.mockResolvedValue([]);
  });

  it("renders primary and redundant capacity separately, flags over-limit, and toggles formula disclosure", async () => {
    mountRack(true);
    expect(await screen.findByText(en.inventory.power.states.over_limit)).toBeInTheDocument();
    expect(screen.getAllByText(/2[\s,]?000 VA/).length).toBeGreaterThanOrEqual(2);
    expect(screen.getByText(/1[\s,]?400 W/)).toBeInTheDocument();
    expect(screen.getByText(/2[\s,]?200 W/)).toBeInTheDocument();
    expect(screen.getByText(/70\.0%/)).toBeInTheDocument();
    expect(screen.getByText(/110\.0%/)).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Feed A" })).toHaveAttribute(
      "href",
      expect.stringContaining("/inventory/resources/Power%20Feeds/feed-a"),
    );

    const toggle = screen.getByRole("button", { name: en.inventory.power.formulaToggle });
    fireEvent.click(toggle);
    expect(await screen.findByText(en.inventory.power.formulaSummary)).toBeInTheDocument();
  });

  it("shows an error alert with retry instead of turning failed queries into zero", async () => {
    mocks.listRackPowerFeeds.mockRejectedValue(new Error("API unavailable"));
    mountRack(true);
    expect(await screen.findByRole("alert")).toHaveTextContent(en.inventory.power.loadError);
    expect(screen.getByRole("button", { name: en.retry })).toBeInTheDocument();
  });

  it("renders nothing when READ:INVENTORY permission is absent", () => {
    mountRack(false);
    expect(screen.queryByText(en.inventory.power.section)).not.toBeInTheDocument();
    expect(mocks.listRackPowerFeeds).not.toHaveBeenCalled();
  });
});
