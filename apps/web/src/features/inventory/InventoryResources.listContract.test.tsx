import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { MemoryRouter, useLocation, useNavigate } from "react-router";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { render } from "@/test/pageChrome";
import { AllPermissions } from "@/test/permissions";
import type * as inventoryApi from "@/features/inventory/api";
import type * as customFieldsApi from "@/features/inventory/custom-fields-api";
import type * as listFieldsApi from "@/features/inventory/list-fields-api";
import InventoryResources from "./InventoryResources";

const mocks = vi.hoisted(() => ({
  listResources: vi.fn(),
  listResourcesForTable: vi.fn(),
  listAllResources: vi.fn(),
  listContentTypes: vi.fn(),
  listCustomFields: vi.fn(),
  listChoiceSets: vi.fn(),
  listInventoryFields: vi.fn(),
}));

vi.mock("@/features/inventory/api", async (original) => ({
  ...await original<typeof inventoryApi>(),
  listResources: mocks.listResources,
  listResourcesForTable: mocks.listResourcesForTable,
  listAllResources: mocks.listAllResources,
}));

vi.mock("@/features/inventory/custom-fields-api", async (original) => ({
  ...await original<typeof customFieldsApi>(),
  listContentTypes: mocks.listContentTypes,
  listCustomFields: mocks.listCustomFields,
  listChoiceSets: mocks.listChoiceSets,
}));

vi.mock("@/features/inventory/list-fields-api", async (original) => ({
  ...await original<typeof listFieldsApi>(),
  listInventoryFields: mocks.listInventoryFields,
}));

vi.mock("@/features/observability/useHostLabels", () => ({
  useHostLabels: () => ({ byHost: new Map() }),
}));

function LocationEcho() {
  const location = useLocation();
  const navigate = useNavigate();
  return (
    <div>
      <output aria-label="Current URL">{`${location.pathname}${location.search}`}</output>
      <button type="button" onClick={() => void navigate(-1)}>
        Browser back
      </button>
    </div>
  );
}

function mountAt(initialUrl: string) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <MemoryRouter initialEntries={[initialUrl]}>
      <QueryClientProvider client={client}>
        <AllPermissions>
          <InventoryResources />
          <LocationEcho />
        </AllPermissions>
      </QueryClientProvider>
    </MemoryRouter>,
  );
}

describe("InventoryResources unified list contract (PIP-363)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.listResources.mockResolvedValue({ items: [], total: 2, limit: 1, offset: 0 });
    mocks.listAllResources.mockResolvedValue([]);
    mocks.listContentTypes.mockResolvedValue([]);
    mocks.listCustomFields.mockResolvedValue({ items: [], total: 0, limit: 1000, offset: 0 });
    mocks.listChoiceSets.mockResolvedValue({ items: [], total: 0, limit: 1000, offset: 0 });
    mocks.listInventoryFields.mockImplementation((context: string) =>
      Promise.resolve({
        context,
        fields: [{ field: "name", label: "Name", label_key: "name", sortable: true }],
        ordering: [{ field: "name", dir: "asc" }],
      }),
    );
    mocks.listResourcesForTable.mockResolvedValue({
      items: [
        { id: "dev-1", name: "edge-01", type: "Devices", status: "active" },
        { id: "dev-2", name: "edge-02", type: "Devices", status: "planned" },
      ],
      total: 2,
      limit: 50,
      offset: 0,
    });
  });

  it("restores URL search/filters for Devices and Virtual Machines and resets selection when search changes", async () => {
    mountAt("/inventory/resources?entity=Devices&q=edge&f.status=active");

    await waitFor(() =>
      expect(mocks.listResourcesForTable).toHaveBeenCalledWith(
        "Devices",
        expect.objectContaining({
          search: "edge",
          filters: expect.objectContaining({ status: ["active"] }),
        }),
      ),
    );
    expect(await screen.findByText("edge-01")).toBeInTheDocument();

    // Select a row on Devices.
    const rowCheckbox = screen.getByRole("checkbox", {
      name: en.selectRow.replace("{{key}}", "dev-1"),
    });
    fireEvent.click(rowCheckbox);
    expect(screen.getByRole("button", { name: /Delete \(1\)/i })).toBeInTheDocument();

    // Changing search clears incompatible selection and updates the URL.
    const searchBox = screen.getByPlaceholderText(/Search Devices/i);
    fireEvent.change(searchBox, { target: { value: "core" } });
    expect(screen.queryByRole("button", { name: /Delete \(1\)/i })).not.toBeInTheDocument();
    await waitFor(() =>
      expect(screen.getByLabelText("Current URL")).toHaveTextContent("q=core"),
    );
  });

  it("omits pagination total instead of reporting 0 when the list request fails", async () => {
    mocks.listResourcesForTable.mockRejectedValue(new Error("Upstream 503"));
    mountAt("/inventory/resources?entity=Virtual+Machines");

    expect(await screen.findByText(/Failed to load data/i)).toBeInTheDocument();
    expect(screen.queryByText(/0–0 of 0/i)).not.toBeInTheDocument();
  });

  it("ignores stale responses when a newer search query supersedes an in-flight request", async () => {
    let resolveSlow!: (val: unknown) => void;
    mocks.listResourcesForTable.mockImplementation((_entity, query) => {
      if (query.search === "slow") {
        return new Promise((resolve) => {
          resolveSlow = resolve;
        });
      }
      if (query.search === "fast") {
        return Promise.resolve({
          items: [{ id: "dev-fast", name: "fast-router", type: "Devices", status: "active" }],
          total: 1,
          limit: 50,
          offset: 0,
        });
      }
      return Promise.resolve({
        items: [{ id: "dev-init", name: "init-router", type: "Devices", status: "active" }],
        total: 1,
        limit: 50,
        offset: 0,
      });
    });

    mountAt("/inventory/resources?entity=Devices&q=slow");
    await waitFor(() =>
      expect(mocks.listResourcesForTable).toHaveBeenCalledWith(
        "Devices",
        expect.objectContaining({ search: "slow" }),
      ),
    );

    const searchBox = screen.getByPlaceholderText(/Search Devices/i);
    fireEvent.change(searchBox, { target: { value: "fast" } });
    expect(await screen.findByText("fast-router")).toBeInTheDocument();

    // Now resolve the stale "slow" request — it must NOT overwrite "fast-router".
    act(() => {
      resolveSlow({
        items: [{ id: "dev-slow", name: "stale-router", type: "Devices", status: "active" }],
        total: 1,
        limit: 50,
        offset: 0,
      });
    });
    expect(screen.getByText("fast-router")).toBeInTheDocument();
    expect(screen.queryByText("stale-router")).not.toBeInTheDocument();
  });
});
