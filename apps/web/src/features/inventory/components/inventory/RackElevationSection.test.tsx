import { fireEvent, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { render } from "@/test/pageChrome";
import { AllPermissions } from "@/test/permissions";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import type * as inventoryApi from "@/features/inventory/api";
import RackElevationSection from "./RackElevationSection";

const mocks = vi.hoisted(() => ({
  listRackDevices: vi.fn(),
  listResources: vi.fn(),
  getResource: vi.fn(),
  updateResource: vi.fn(),
}));

vi.mock("@/features/inventory/api", async (original) => ({
  ...await original<typeof inventoryApi>(),
  listRackDevices: mocks.listRackDevices,
  listResources: mocks.listResources,
  getResource: mocks.getResource,
  updateResource: mocks.updateResource,
}));

const DENY_ALL: PermissionsValue = {
  roles: [],
  isAdmin: false,
  userId: "test-deny",
  scopeKey: "test:deny",
  can: () => false,
  canAny: () => false,
  hasRole: () => false,
};

function mountRack(readable = true) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const content = (
    <MemoryRouter initialEntries={["/inventory/resources/Racks/rack-1"]}>
      <QueryClientProvider client={client}>
        <RackElevationSection
          resource={{ id: "rack-1", name: "R-101", type: "Racks", uHeight: "6" }}
          raw={{ id: "rack-1", name: "R-101", u_height: 6, starting_unit: 1, desc_units: false }}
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

describe("RackElevationSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.listResources.mockResolvedValue({
      items: [
        { id: "dt-2u", name: "Core Switch 2U", type: "Device Types", uHeight: "2", isFullDepth: true },
        { id: "dt-0u", name: "Vertical PDU", type: "Device Types", uHeight: "0", isFullDepth: false },
      ],
      total: 2,
      limit: 1000,
      offset: 0,
    });
    mocks.listRackDevices.mockResolvedValue([
      {
        id: "dev-1",
        name: "core-sw-1",
        type: "Devices",
        position: "5",
        face: "front",
        deviceTypeId: "dt-2u",
      },
      {
        id: "dev-pdu",
        name: "pdu-left",
        type: "Devices",
        position: undefined,
        face: "rear",
        deviceTypeId: "dt-0u",
      },
      {
        id: "dev-oob",
        name: "oob-server",
        type: "Devices",
        position: "6",
        face: "front",
        deviceTypeId: "dt-2u",
      },
    ]);
  });

  it("renders front/rear elevations, full-depth rear block, zero-U, invalid placements, zoom, and list view", async () => {
    mountRack(true);
    const front = await screen.findByTestId("rack-elevation-face-front");
    const rear = screen.getByTestId("rack-elevation-face-rear");

    expect(within(front).getByRole("link", { name: "core-sw-1" })).toHaveAttribute(
      "href",
      expect.stringContaining("/inventory/resources/Devices/dev-1"),
    );
    expect(within(rear).getByText(en.inventory.rackElevation.fullDepthBlocked)).toBeInTheDocument();
    expect(screen.getByText(en.inventory.rackElevation.zeroUHeading)).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "pdu-left" })).toBeInTheDocument();
    expect(screen.getByRole("alert")).toHaveTextContent("oob-server");

    // Zoom in/out buttons work
    const zoomIn = screen.getByRole("button", { name: en.inventory.rackElevation.zoomIn });
    fireEvent.click(zoomIn);
    expect(zoomIn).toBeDisabled();

    // Accessible list alternative shows all devices including zero-U and invalid
    fireEvent.click(screen.getByRole("button", { name: en.inventory.rackElevation.viewList }));
    const listTable = await screen.findByTestId("rack-elevation-list");
    expect(within(listTable).getByRole("link", { name: "core-sw-1" })).toBeInTheDocument();
    expect(within(listTable).getByRole("link", { name: "pdu-left" })).toBeInTheDocument();
    expect(within(listTable).getByRole("link", { name: "oob-server" })).toBeInTheDocument();
  });

  it("shows an error alert with retry on API failure", async () => {
    mocks.listRackDevices.mockRejectedValue(new Error("boom"));
    mountRack(true);
    expect(await screen.findByRole("alert")).toHaveTextContent(en.inventory.rackElevation.loadError);
    expect(screen.getByRole("button", { name: en.retry })).toBeInTheDocument();
  });

  it("renders nothing when READ:INVENTORY permission is absent", () => {
    mountRack(false);
    expect(screen.queryByText(en.inventory.rackElevation.section)).not.toBeInTheDocument();
    expect(mocks.listRackDevices).not.toHaveBeenCalled();
  });

  it("blocks invalid/colliding placement drafts and saves valid moves via updateResource", async () => {
    mocks.getResource.mockResolvedValue({
      id: "dev-1",
      name: "core-sw-1",
      type: "Devices",
      siteId: "site-1",
      roleId: "role-1",
      deviceTypeId: "dt-2u",
      rackId: "rack-1",
      position: "5",
      face: "front",
    });
    mocks.updateResource.mockResolvedValue({
      id: "dev-1",
      name: "core-sw-1",
      type: "Devices",
      rackId: "rack-1",
      position: "1",
      face: "rear",
    });

    mountRack(true);
    const moveButton = await screen.findByRole("button", { name: "Move core-sw-1" });
    fireEvent.click(moveButton);

    const form = await screen.findByTestId("rack-placement-form");
    const posInput = within(form).getByLabelText(en.inventory.rackElevation.placementPositionLabel);
    const faceSelect = within(form).getByLabelText(en.inventory.rackElevation.placementFaceLabel);
    const saveBtn = within(form).getByRole("button", {
      name: en.inventory.rackElevation.placementSave,
    });

    // Out-of-bounds (2U at U6 in a 6U rack) disables save and shows error
    fireEvent.change(posInput, { target: { value: "6" } });
    expect(saveBtn).toBeDisabled();
    expect(within(form).getByRole("alert")).toHaveTextContent(
      en.inventory.rackElevation.reasons.out_of_bounds,
    );

    // Valid slot U1..U2 rear enables save with preview
    fireEvent.change(posInput, { target: { value: "1" } });
    fireEvent.change(faceSelect, { target: { value: "rear" } });
    expect(saveBtn).toBeEnabled();
    expect(within(form).getByRole("status")).toHaveTextContent("U1–U2");

    fireEvent.click(saveBtn);
    await screen.findByTestId("rack-elevation-face-front");
    expect(mocks.updateResource).toHaveBeenCalledWith(
      "Devices",
      "dev-1",
      expect.objectContaining({ rackId: "rack-1", position: "1", face: "rear" }),
    );
  });

  it("shows server conflict error without closing the form when save fails", async () => {
    mocks.getResource.mockResolvedValue({
      id: "dev-1",
      name: "core-sw-1",
      type: "Devices",
      rackId: "rack-1",
      position: "5",
      face: "front",
    });
    mocks.updateResource.mockRejectedValue(
      new Error("Rack unit collision at U1..U2 (front) with `other-srv`"),
    );

    mountRack(true);
    fireEvent.click(await screen.findByRole("button", { name: "Move core-sw-1" }));
    const form = await screen.findByTestId("rack-placement-form");
    fireEvent.change(
      within(form).getByLabelText(en.inventory.rackElevation.placementPositionLabel),
      { target: { value: "1" } },
    );
    fireEvent.click(
      within(form).getByRole("button", { name: en.inventory.rackElevation.placementSave }),
    );

    expect(await within(form).findByRole("alert")).toHaveTextContent("Rack unit collision");
  });
});
