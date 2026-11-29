import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import { changeAppLanguage } from "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { ApiError } from "@/shared/api/client";
import SyncMappingList from "./SyncMappingList";
import type { MappingConfiguration } from "@/shared/api/types";

const apiMocks = vi.hoisted(() => ({
  listMappingConfigurations: vi.fn(),
  deleteMappingConfiguration: vi.fn(),
  getProvider: vi.fn(),
}));

vi.mock("./sync-mapping-api", async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  listMappingConfigurations: apiMocks.listMappingConfigurations,
  deleteMappingConfiguration: apiMocks.deleteMappingConfiguration,
}));

vi.mock("./sync-api", async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  getProvider: apiMocks.getProvider,
}));

vi.mock("@/shared/hooks/useTablePageSize", () => ({
  useTablePageSize: () => ({ value: 25, setValue: vi.fn() }),
}));

const PROVIDER_ID = "01a0f419-0000-4000-8000-000000000001";
const OTHER_PROVIDER_ID = "01a0f419-0000-4000-8000-000000000002";
const LOGICAL_ID = "aaaaaaaa-0000-4000-8000-000000000001";
const MAPPING_REF = `${LOGICAL_ID}:1`;

function permissions(readOnly = false): PermissionsValue {
  return {
    can: () => !readOnly,
    canAny: () => !readOnly,
    hasRole: () => false,
    roles: [],
    userId: null,
    scopeKey: `test:scope:${String(readOnly)}`,
    isAdmin: !readOnly,
  };
}

function mappingConfig(overrides: Partial<MappingConfiguration> = {}): MappingConfiguration {
  return {
    id: MAPPING_REF,
    logical_id: LOGICAL_ID,
    name: "Inventory pull",
    version: 1,
    is_latest: true,
    provider_id: PROVIDER_ID,
    target: { kind: "local_inventory" },
    status: "active",
    direction: "pull",
    conflict_mode: "source_wins",
    entity_mappings: [],
    created_at: "2026-01-01T00:00:00Z",
    in_flight_job_count: 0,
    ...overrides,
  };
}

function manyConfigs(count: number): MappingConfiguration[] {
  return Array.from({ length: count }, (_, index) => {
    const suffix = String(index + 1).padStart(12, "0");
    const logical = `bbbbbbbb-0000-4000-8000-${suffix}`;
    return mappingConfig({
      logical_id: logical,
      id: `${logical}:1`,
      name: `Config ${String(index + 1).padStart(2, "0")}`,
    });
  });
}

function renderList(
  path: string,
  options: { providerId?: string; readOnly?: boolean } = {},
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  function LocationProbe() {
    const location = useLocation();
    return <output aria-label="Current URL">{location.pathname}{location.search}{location.hash}</output>;
  }
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[path]}>
        <AllPermissions>
          <PermissionsContext.Provider value={permissions(options.readOnly)}>
            <Routes>
              <Route path="/inventory/sync/mappings" element={<><SyncMappingList providerId={options.providerId} /><LocationProbe /></>} />
              <Route path="/inventory/sync/:providerId/mappings" element={<><SyncMappingList providerId={options.providerId} /><LocationProbe /></>} />
              <Route path="/inventory/sync/mappings/:id/:mode" element={<LocationProbe />} />
              <Route path="/inventory/sync/:providerId/mappings/new" element={<LocationProbe />} />
            </Routes>
          </PermissionsContext.Provider>
        </AllPermissions>
      </MemoryRouter>
    </QueryClientProvider>,
  );
  return client;
}

function currentUrl(): string {
  return screen.getByLabelText("Current URL").textContent ?? "";
}

beforeEach(async () => {
  vi.clearAllMocks();
  await changeAppLanguage("en");
  apiMocks.deleteMappingConfiguration.mockResolvedValue(undefined);
  apiMocks.getProvider.mockResolvedValue({
    id: PROVIDER_ID,
    providerId: "netbox",
    name: "NetBox Main",
    config: {},
    enabled: true,
    secretFields: [],
  });
  apiMocks.listMappingConfigurations.mockResolvedValue({
    items: [mappingConfig({ in_flight_job_count: 2 })],
    total: 1,
    limit: 500,
    offset: 0,
  });
});

describe("SyncMappingList embedded in a source", () => {
  it("owns no page heading or section links but keeps the create action", async () => {
    renderList(`/inventory/sync/${PROVIDER_ID}/mappings`, { providerId: PROVIDER_ID });

    await screen.findByText("Inventory pull");
    expect(screen.queryByRole("heading", { level: 1 })).not.toBeInTheDocument();
    expect(
      screen.queryByRole("navigation", { name: en.inventory.sync.sectionsLabel }),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: en.sync.mapping.newConfig })).toBeInTheDocument();
    // The section already names the source, so the column is not repeated.
    expect(screen.queryByText(PROVIDER_ID)).not.toBeInTheDocument();
    expect(apiMocks.getProvider).not.toHaveBeenCalled();
  });

  it("opens the canonical editor with the scoped origin and the visible filters", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({
      items: [mappingConfig({ in_flight_job_count: 2 })],
      total: 1,
    });
    renderList(
      `/inventory/sync/${PROVIDER_ID}/mappings?ruleSearch=inv&ruleDirection=pull#fields`,
      { providerId: PROVIDER_ID, readOnly: true },
    );

    const row = await screen.findByRole("button", { name: /Inventory pull/ });
    expect(screen.queryByRole("button", { name: en.sync.mapping.newConfig })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /actions:/i })).not.toBeInTheDocument();
    expect(apiMocks.listMappingConfigurations).toHaveBeenCalledWith(
      expect.objectContaining({ provider_id: PROVIDER_ID, search: "inv", direction: ["pull"] }),
    );

    fireEvent.click(row);
    expect(await screen.findByLabelText("Current URL")).toHaveTextContent(
      `/inventory/sync/mappings/${MAPPING_REF}/readonly?ruleSearch=inv&ruleDirection=pull&provider=${PROVIDER_ID}#fields`,
    );
    expect(apiMocks.deleteMappingConfiguration).not.toHaveBeenCalled();
  });

  it("opens the scoped create route with the provider origin and no second editor route", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({ items: [], total: 0 });
    renderList(`/inventory/sync/${PROVIDER_ID}/mappings?ruleSearch=inv`, { providerId: PROVIDER_ID });

    fireEvent.click(
      (
        await screen.findAllByRole("button", { name: en.sync.mapping.newConfig })
      )[0]!,
    );
    await waitFor(() => expect(currentUrl()).toContain(`/inventory/sync/${PROVIDER_ID}/mappings/new`));
    expect(currentUrl()).toContain(`provider=${PROVIDER_ID}`);
    expect(currentUrl()).toContain("ruleSearch=inv");
    expect(currentUrl()).not.toContain("/inventory/sync/mappings/new");
  });

  it("restores scoped search, direction, sort and page from the URL", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({ items: manyConfigs(30), total: 30 });
    renderList(
      `/inventory/sync/${PROVIDER_ID}/mappings?ruleSearch=inv&ruleDirection=pull&ruleSort=name:desc&rulePage=2`,
      { providerId: PROVIDER_ID },
    );

    expect(await screen.findByText("Config 26")).toBeInTheDocument();
    expect(screen.queryByText("Config 25")).not.toBeInTheDocument();
    expect(screen.getByPlaceholderText(en.sync.mapping.searchPlaceholder)).toHaveValue("inv");
    expect(apiMocks.listMappingConfigurations).toHaveBeenCalledWith(
      expect.objectContaining({
        provider_id: PROVIDER_ID,
        search: "inv",
        direction: ["pull"],
        sort: "name",
        order: "desc",
      }),
    );
  });

  it("writes a typed search back to the URL and resets the page", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({ items: manyConfigs(30), total: 30 });
    renderList(`/inventory/sync/${PROVIDER_ID}/mappings?ruleSearch=inv&rulePage=2`, {
      providerId: PROVIDER_ID,
    });
    await screen.findByText("Config 26");

    fireEvent.change(screen.getByPlaceholderText(en.sync.mapping.searchPlaceholder), {
      target: { value: "netbox" },
    });

    await waitFor(() => expect(currentUrl()).toContain("ruleSearch=netbox"), { timeout: 1500 });
    expect(currentUrl()).not.toContain("rulePage=");
    await waitFor(() =>
      expect(apiMocks.listMappingConfigurations).toHaveBeenLastCalledWith(
        expect.objectContaining({ provider_id: PROVIDER_ID, search: "netbox" }),
      ),
    );
  });

  it("keeps create/edit/delete and the empty action out of reach without the capability", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({ items: [], total: 0 });
    renderList(`/inventory/sync/${PROVIDER_ID}/mappings`, {
      providerId: PROVIDER_ID,
      readOnly: true,
    });

    await waitFor(() => expect(apiMocks.listMappingConfigurations).toHaveBeenCalled());
    expect(screen.queryByRole("button", { name: en.sync.mapping.newConfig })).not.toBeInTheDocument();
    expect(await screen.findByText(en.sync.mapping.noConfigurations)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /actions:/i })).not.toBeInTheDocument();
  });
});

describe("SyncMappingList versions and actions", () => {
  it("opens the exact older version that was clicked, not the latest", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({
      items: [
        mappingConfig({ id: `${LOGICAL_ID}:3`, version: 3, is_latest: true }),
        mappingConfig({ id: `${LOGICAL_ID}:1`, version: 1, is_latest: false }),
      ],
      total: 2,
    });
    renderList("/inventory/sync/mappings");

    fireEvent.click(await screen.findByRole("button", { name: "v1" }));

    expect(await screen.findByLabelText("Current URL")).toHaveTextContent(
      `/inventory/sync/mappings/${LOGICAL_ID}:1/readonly`,
    );
    expect(currentUrl()).not.toContain(":3/readonly");
  });

  it("freezes the confirmed mapping version across refresh and restores action focus on cancel", async () => {
    const client = renderList(`/inventory/sync/${PROVIDER_ID}/mappings`, { providerId: PROVIDER_ID });
    const trigger = await screen.findByRole("button", { name: `${en.actions}: Inventory pull` });
    fireEvent.keyDown(trigger, { key: "Enter" });
    fireEvent.click(await screen.findByRole("menuitem", { name: en.delete }));
    expect(await screen.findByRole("alertdialog")).toHaveTextContent("Inventory pull");
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    await waitFor(() => expect(trigger).toHaveFocus());
    fireEvent.keyDown(trigger, { key: "Enter" });
    fireEvent.click(await screen.findByRole("menuitem", { name: en.delete }));
    await screen.findByRole("alertdialog");
    act(() => client.setQueriesData({ queryKey: ["sync", "mapping-configurations"] }, {
      items: [mappingConfig({ id: "new-version", name: "Renamed mapping", version: 2 })], total: 1,
    }));
    expect(screen.getByRole("alertdialog")).toHaveTextContent("Inventory pull");
    expect(screen.getByRole("alertdialog")).not.toHaveTextContent("Renamed mapping");
    fireEvent.click(screen.getByRole("button", { name: en.delete }));
    await waitFor(() => expect(apiMocks.deleteMappingConfiguration).toHaveBeenCalledWith(MAPPING_REF));
  });
});

describe("SyncMappingList source and in-flight facts", () => {
  it("renders the readable source name once per provider and keeps the UUID secondary", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({
      items: [
        mappingConfig(),
        mappingConfig({
          logical_id: "aaaaaaaa-0000-4000-8000-000000000002",
          id: "aaaaaaaa-0000-4000-8000-000000000002:1",
          name: "Inventory push",
        }),
      ],
      total: 2,
    });
    renderList("/inventory/sync/mappings");

    const links = await screen.findAllByRole("link", { name: "NetBox Main" });
    expect(links).toHaveLength(2);
    expect(links[0]).toHaveAttribute("href", `/inventory/sync/${PROVIDER_ID}`);
    expect(apiMocks.getProvider).toHaveBeenCalledTimes(1);
    expect(apiMocks.getProvider).toHaveBeenCalledWith(PROVIDER_ID);
    expect(screen.getAllByText(PROVIDER_ID)).toHaveLength(2);
    expect(
      screen.getAllByRole("button", {
        name: en.connections.inspector.copyFieldValue.replace("{{field}}", en.sync.mapping.providerLabel),
      }),
    ).toHaveLength(2);
  });

  it("states a forbidden or missing source and never leaks the backend body", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({
      items: [
        mappingConfig(),
        mappingConfig({
          logical_id: "aaaaaaaa-0000-4000-8000-000000000002",
          id: "aaaaaaaa-0000-4000-8000-000000000002:1",
          provider_id: OTHER_PROVIDER_ID,
        }),
      ],
      total: 2,
    });
    apiMocks.getProvider.mockImplementation((id: string) =>
      id === PROVIDER_ID
        ? Promise.reject(new ApiError({ status: 403, message: "private forbidden detail" }))
        : Promise.reject(new Error("private transport detail")),
    );
    renderList("/inventory/sync/mappings");

    expect(await screen.findByRole("link", { name: en.inventory.sync.sourceDetail.readForbidden })).toBeInTheDocument();
    expect(await screen.findByRole("link", { name: "Source name unavailable" })).toBeInTheDocument();
    expect(screen.queryByText(/private forbidden detail/)).not.toBeInTheDocument();
    expect(screen.queryByText(/private transport detail/)).not.toBeInTheDocument();
  });

  it("never sends a non-UUID provider id to the provider API", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({
      items: [mappingConfig({ provider_id: "provider-1" })],
      total: 1,
    });
    renderList("/inventory/sync/mappings");

    expect(await screen.findByRole("link", { name: "Source not found" })).toBeInTheDocument();
    expect(apiMocks.getProvider).not.toHaveBeenCalled();
  });

  it("renders a positive in-flight count with a source-runs link, never a version jobs route", async () => {
    renderList(`/inventory/sync/${PROVIDER_ID}/mappings`, { providerId: PROVIDER_ID });

    const status = await screen.findByRole("status", { name: "2 in-flight jobs" });
    expect(status).toHaveTextContent(/in-flight/);
    expect(status.closest("a")).toBeNull();
    const runs = screen.getByRole("link", { name: "Source runs" });
    expect(runs).toHaveAttribute("href", `/inventory/sync/${PROVIDER_ID}/runs`);
    expect(document.querySelector('a[href*="/jobs"]')).toBeNull();
  });

  it("does not present the zero wire count as the absence of runs", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({
      items: [mappingConfig({ in_flight_job_count: 0 })],
      total: 1,
    });
    renderList(`/inventory/sync/${PROVIDER_ID}/mappings`, { providerId: PROVIDER_ID });

    await screen.findByText("Inventory pull");
    expect(screen.queryByRole("status", { name: /in-flight/ })).not.toBeInTheDocument();
    expect(screen.queryByText(/in-flight/)).not.toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Source runs" })).not.toBeInTheDocument();
  });
});

describe("SyncMappingList list states", () => {
  it("shows loading without an empty result claim", () => {
    apiMocks.listMappingConfigurations.mockReturnValue(new Promise(() => {}));
    renderList("/inventory/sync/mappings");

    expect(apiMocks.listMappingConfigurations).toHaveBeenCalled();
    expect(screen.queryByText(en.sync.mapping.noConfigurations)).not.toBeInTheDocument();
  });

  it("shows a generic load failure with retry and no raw backend detail", async () => {
    apiMocks.listMappingConfigurations.mockRejectedValue(new Error("private backend detail"));
    renderList("/inventory/sync/mappings");

    expect(await screen.findByText(en.dataTable.errorTitle)).toBeInTheDocument();
    expect(screen.getByText(en.dataTable.errorDescription)).toBeInTheDocument();
    expect(screen.queryByText(/private backend detail/)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: en.retry ?? "Retry" })).toBeInTheDocument();
  });

  it("shows an access refusal rather than an empty rules section or a retry", async () => {
    apiMocks.listMappingConfigurations.mockRejectedValue(new ApiError({ status: 403, message: "backend-only authorization detail" }));
    renderList(`/inventory/sync/${PROVIDER_ID}/mappings`, { providerId: PROVIDER_ID });

    expect(await screen.findByRole("alert")).toHaveTextContent(en.inventory.sync.sourceDetail.readForbidden);
    expect(screen.queryByText(en.sync.mapping.noConfigurations)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: en.retry })).not.toBeInTheDocument();
  });

  it("marks a bounded rules response as incomplete and does not call a historical version latest", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({
      items: [mappingConfig({ is_latest: false })], total: 2,
    });
    renderList(`/inventory/sync/${PROVIDER_ID}/mappings`, { providerId: PROVIDER_ID });

    expect(await screen.findByText(en.sync.mapping.listIncomplete)).toBeInTheDocument();
    expect(screen.queryByText(/\(latest\)/i)).not.toBeInTheDocument();
  });

  it("does not show zero rules to a reader when the API omitted the count", async () => {
    apiMocks.listMappingConfigurations.mockResolvedValue({ items: [], limit: 500, offset: 0 });
    renderList("/inventory/sync/mappings", { readOnly: true });

    expect(await screen.findByRole("heading", { level: 3 })).toHaveTextContent("Rule count is unknown");
    expect(screen.queryByText(en.sync.mapping.noConfigurations)).not.toBeInTheDocument();
    expect(screen.getByRole("navigation", { name: en.inventory.sync.sectionsLabel })).not.toHaveTextContent("(0)");
  });
});
