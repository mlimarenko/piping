import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { useState } from "react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation, useNavigate } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AllPermissions } from "@/test/permissions";
import { buildPermissions, PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import { changeAppLanguage } from "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import type { CurrentUser } from "@/features/auth/api";
import type { MappingConfiguration } from "@/shared/api/types";
import { ApiError } from "@/shared/api/client";
import { notify } from "@/shared/lib/notifications";
import { mappingConfigurationQueryKey } from "./sync-mapping-api";
import SyncMappingEditor from "./SyncMappingEditor";

const api = vi.hoisted(() => ({ get: vi.fn(), update: vi.fn(), create: vi.fn(), providers: vi.fn(), operators: vi.fn(), suggest: vi.fn(), nativeResource: vi.fn(), sourceResource: vi.fn(), sourceCatalogue: vi.fn(), sample: vi.fn(), preview: vi.fn(), boundPreview: vi.fn() }));
vi.mock("./sync-api", async importOriginal => ({ ...await importOriginal<Record<string, unknown>>(), listProviders: api.providers }));
vi.mock("./sync-mapping-api", async importOriginal => ({
  ...await importOriginal<Record<string, unknown>>(),
  getMappingConfiguration: api.get, updateMappingConfiguration: api.update, createMappingConfiguration: api.create,
  listOperators: api.operators,
  suggestReverse: api.suggest,
  getSampleRecord: api.sample,
  previewMapping: api.preview,
  previewBoundSelection: api.boundPreview,
  listLocalInventoryResources: api.nativeResource,
  getSourceCatalogue: api.sourceCatalogue,
}));
vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

const config: MappingConfiguration = {
  id: "mapping-1", logical_id: "logical-1", name: "Inventory pull", version: 1,
  is_latest: true, provider_id: "provider-1", target: { kind: "local_inventory" }, status: "active",
  direction: "pull", conflict_mode: "source_wins", entity_mappings: [], created_at: "2026-01-01T00:00:00Z", in_flight_job_count: 0,
};

const configured: MappingConfiguration = { ...config, entity_mappings: [{
  id: "entity-1", source_entity: "dcim.devices", target_entity: "Devices", enabled: true,
  field_mappings: [{ id: "field-1", source_field: "name", target_field: "name", enabled: true,
    forward_transform: { operator: "trim", args: { field: "name" } }, reverse_transform: null }],
}] };

const PROVIDER_ID = "01a0f419-0000-4000-8000-000000000001";

function LocationProbe() {
  const location = useLocation();
  return <output aria-label="Current URL">{location.pathname}{location.search}{location.hash}</output>;
}

function renderEditor(
  path = "/inventory/sync/mappings/mapping-1/edit",
  permissions?: PermissionsValue,
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } }),
) {
  const withPermissions = (value?: PermissionsValue) => <QueryClientProvider client={client}><AllPermissions>
    <MemoryRouter initialEntries={["/inventory/sync/mappings", path]} initialIndex={1}>
      <PermissionsContext.Provider value={value ?? { can: () => true, canAny: () => true, hasRole: () => true, roles: [], userId: null, scopeKey: "test:allow", isAdmin: true }}>
      <Routes>
        <Route path="/inventory/sync/mappings" element={<h1>Mapping list</h1>} />
        <Route path="/inventory/sync/:providerId/mappings" element={<h1>Mapping list</h1>} />
        <Route path="/inventory/sync/mappings/new" element={<SyncMappingEditor />} />
        <Route path="/inventory/sync/:providerId/mappings/new" element={<SyncMappingEditor />} />
        <Route path="/inventory/sync/mappings/:id/:mode" element={<><SyncMappingEditor /><LocationProbe /></>} />
      </Routes>
      </PermissionsContext.Provider>
    </MemoryRouter>
  </AllPermissions></QueryClientProvider>;
  const { rerender } = render(withPermissions(permissions));
  return { client, setPermissions: (value: PermissionsValue) => rerender(withPermissions(value)) };
}

beforeEach(async () => {
  vi.clearAllMocks();
  await changeAppLanguage("en");
  api.get.mockResolvedValue(config);
  api.providers.mockResolvedValue({ items: [], total: 0 });
  api.update.mockResolvedValue({ ...config, id: "mapping-2", version: 2 });
  api.operators.mockResolvedValue([]);
  api.nativeResource.mockResolvedValue({ resources: [
    { sourceEntity: "dcim.devices", targetEntity: "Devices",
      fields: [{ name: "name", fieldType: "string", required: true }, { name: "status", fieldType: "string", required: false }] },
  ] });
  api.sourceCatalogue.mockResolvedValue(sourceCatalogueFixture());
});

describe("SyncMappingEditor workbench", () => {
  it("only observes bound VMs on demand from a fresh clean saved version and drops the old actor's result", async () => {
    const ruleId = `${PROVIDER_ID}:2`;
    const saved: MappingConfiguration = {
      ...configured,
      id: ruleId,
      logical_id: PROVIDER_ID,
      version: 2,
      has_selection: true,
      entity_mappings: [{
        id: "vm-mapping", source_entity: "virtualization.virtual-machines",
        target_entity: "piping.inventory.virtualmachine", enabled: true,
        field_mappings: [{
          id: "vm-name", source_field: "name", target_field: "name", enabled: true,
          forward_transform: { operator: "identity", args: { field: "name" } }, reverse_transform: null,
        }],
      }],
    };
    const principal = (id: string, execute: boolean) => buildPermissions({
      id, username: id, email: `${id}@example.test`, roles: ["inventory-editor"],
      capabilities: [
        { action: "READ", resourceType: "INVENTORY" },
        { action: "UPDATE", resourceType: "INVENTORY" },
        { action: "EXECUTE", resourceType: "INVENTORY" },
      ],
      uiCapabilities: execute ? [{ action: "EXECUTE", resourceType: "INVENTORY" }] : [],
    });
    api.get.mockResolvedValueOnce(saved).mockResolvedValue({ ...saved, is_latest: false });
    let finish!: (page: unknown) => void;
    api.boundPreview.mockReturnValueOnce(new Promise<unknown>((resolve) => { finish = resolve; }));
    const { setPermissions } = renderEditor(
      `/inventory/sync/mappings/${PROVIDER_ID.toUpperCase()}:002/edit`,
      principal("first-editor", false),
    );
    const action = { name: /preview visible bound VMs/i };
    await screen.findByRole("textbox", { name: /configuration name/i });
    expect(screen.queryByRole("button", action)).not.toBeInTheDocument();
    setPermissions(principal("first-editor", true));
    await screen.findByRole("button", action);
    const name = screen.getByRole("textbox", { name: /configuration name/i });
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    expect(api.boundPreview).not.toHaveBeenCalled();

    fireEvent.change(name, { target: { value: "Unsaved name" } });
    expect(screen.queryByRole("button", action)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /save as v3/i })).toBeEnabled();
    expect(api.boundPreview).not.toHaveBeenCalled();
    fireEvent.change(name, { target: { value: saved.name } });
    fireEvent.click(await screen.findByRole("button", action));
    expect(api.boundPreview).toHaveBeenCalledExactlyOnceWith(
      ruleId, { limit: 25, offset: 0 }, expect.any(AbortSignal),
    );
    const signal: unknown = api.boundPreview.mock.calls[0]?.[2];
    if (!(signal instanceof AbortSignal)) throw new Error("Expected an AbortSignal");
    setPermissions(principal("second-editor", true));
    expect(signal.aborted).toBe(true);
    await act(async () => finish({
      scope: "visible_bound_virtual_machines", mapping_version: ruleId, limit: 25, offset: 0,
      total: 1, items: [{
        local_id: "first-editors-visible-vm", outcome: "included", reason: { reason: "unfiltered" },
      }],
    }));
    await screen.findByRole("heading", { name: "Inventory pull v2" });
    expect(api.get).toHaveBeenCalledTimes(2);
    expect(api.get).toHaveBeenLastCalledWith(ruleId, expect.any(AbortSignal));
    expect(screen.queryByText("first-editors-visible-vm")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", action)).not.toBeInTheDocument();
    expect(api.boundPreview).toHaveBeenCalledTimes(1);
  });

  it("keeps the reverse disclosure focusable in read-only mode without enabling edits", async () => {
    const entity = configured.entity_mappings[0];
    if (!entity || !entity.field_mappings[0]) throw new Error("Expected configured field mapping");
    api.get.mockResolvedValue({ ...configured, entity_mappings: [{ ...entity, field_mappings: [{
      ...entity.field_mappings[0],
      reverse_transform: { operator: "concat", canonical_json: '{"op":"concat","args":[1,2]}' },
    }] }] });
    renderEditor("/inventory/sync/mappings/mapping-1/readonly");
    fireEvent.click(await screen.findByRole("treeitem", { name: /name/ }));
    const disclosure = screen.getByRole("button", { name: /reverse transform/i });
    expect(disclosure).toBeEnabled();
    disclosure.focus();
    expect(disclosure).toHaveFocus();
    expect(screen.getByRole("combobox", { name: /operator.*forward/i })).toBeDisabled();
    expect(screen.getByRole("textbox", { name: /field path/i })).toBeDisabled();
    expect(screen.queryByRole("button", { name: en.sync.mapping.clearReverse })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: en.sync.mapping.suggestReverse })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /save as/i })).not.toBeInTheDocument();
    expect(screen.getByText(en.sync.mapping.savedExpressionNotEditable)).toBeInTheDocument();
    fireEvent.click(disclosure);
    expect(disclosure).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByText(en.sync.mapping.savedExpressionNotEditable)).not.toBeInTheDocument();
    fireEvent.click(disclosure);
    expect(disclosure).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText(en.sync.mapping.savedExpressionNotEditable)).toBeInTheDocument();
    fireEvent.keyDown(screen.getByRole("tab", { name: en.sync.mapping.tabSettings }), { key: "Enter" });
    expect(screen.getByRole("switch", { name: en.sync.mapping.entityEnabled })).toBeDisabled();
    expect(api.update).not.toHaveBeenCalled();
    expect(api.suggest).not.toHaveBeenCalled();
  });

  it("preserves opaque nested concat and its large integer through JSON wire steps and preview", async () => {
    const canonical = '{"op":"concat","args":[{"field":"name"},{"op":"upper","args":[{"field":"status"}]},{"literal":9007199254740993}]}';
    const expression = { operator: "concat" as const, canonical_json: canonical };
    const entity = configured.entity_mappings[0];
    if (!entity || !entity.field_mappings[0]) throw new Error("Expected configured field mapping");
    const saved: MappingConfiguration = { ...configured, entity_mappings: [{ ...entity, field_mappings: [
      { ...entity.field_mappings[0], forward_transform: expression, reverse_transform: expression },
      { id: "field-2", source_field: "status", target_field: "status", enabled: true, forward_transform: { operator: "trim", args: { field: "status" } }, reverse_transform: null },
    ] }] };
    api.get.mockResolvedValue(JSON.parse(JSON.stringify(saved)));
    api.sample.mockResolvedValue({ name: "old", status: " active " });
    api.preview.mockResolvedValue({ result: {}, errors: [], warnings: [] });
    renderEditor();
    fireEvent.click(await screen.findByRole("treeitem", { name: /name/ }));
    expect(screen.getAllByText("concat")).toHaveLength(2);
    expect(screen.getAllByText(en.sync.mapping.savedExpressionNotEditable)).toHaveLength(2);
    expect(screen.queryByText("identity")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("treeitem", { name: /status/ }));
    fireEvent.change(screen.getByRole("textbox", { name: /field path/i }), { target: { value: "name" } });
    fireEvent.keyDown(screen.getByRole("tab", { name: en.sync.mapping.tabPreview }), { key: "Enter" });
    await waitFor(() => expect(api.preview).toHaveBeenCalledWith(expect.objectContaining({
      entity_mappings: [expect.objectContaining({ field_mappings: [
        expect.objectContaining({ forward_transform: expression, reverse_transform: expression }),
        expect.objectContaining({ forward_transform: { operator: "trim", args: { field: "name" } } }),
      ] })],
    }), { name: "old", status: " active " }, expect.any(AbortSignal)));
    const sent = JSON.parse(JSON.stringify(api.preview.mock.calls[0]?.[0]));
    expect(sent.entity_mappings[0].field_mappings[0].forward_transform.canonical_json).toBe(canonical);
    expect(sent.entity_mappings[0].field_mappings[0].reverse_transform.canonical_json).toBe(canonical);
  });

  it("previews the edited expression without saving a mapping version", async () => {
    api.get.mockResolvedValue(configured);
    api.sample.mockResolvedValue({ name: "old", status: "  active  " });
    api.preview.mockResolvedValue({ result: { Devices: { name: "active" } }, errors: [], warnings: [] });
    renderEditor();
    fireEvent.click(await screen.findByRole("treeitem", { name: /name/ }));
    expect(api.nativeResource).not.toHaveBeenCalled();
    fireEvent.change(screen.getByRole("textbox", { name: /field path/i }), { target: { value: "status" } });
    fireEvent.keyDown(screen.getByRole("tab", { name: en.sync.mapping.tabPreview }), { key: "Enter" });
    await waitFor(() => expect(api.preview).toHaveBeenCalledWith(expect.objectContaining({
      source_provider_id: configured.provider_id,
      entity_mappings: [expect.objectContaining({ field_mappings: [
        expect.objectContaining({ forward_transform: { operator: "trim", args: { field: "status" } } }),
      ] })],
    }), { name: "old", status: "  active  " }, expect.any(AbortSignal)));
    expect(screen.getByText(en.sync.mapping.samplePreviewScope)).toBeInTheDocument();
    expect(api.sourceCatalogue).not.toHaveBeenCalled();
    expect(api.nativeResource).toHaveBeenCalledWith();
    expect(api.update).not.toHaveBeenCalled();
    expect(api.create).not.toHaveBeenCalled();
  });

  it.each([false, true])("exposes only persisted entity settings (readonly: %s)", async readonly => {
    const saved: MappingConfiguration = { ...configured, id: "mapping-2", version: 2,
      entity_mappings: configured.entity_mappings.map(entity => ({ ...entity, enabled: false })) };
    api.get.mockResolvedValueOnce(configured).mockResolvedValue(saved);
    api.update.mockResolvedValue(saved);
    renderEditor(`/inventory/sync/mappings/mapping-1/${readonly ? "readonly" : "edit"}`);
    await screen.findByRole("heading", { name: "Inventory pull v1" });
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    fireEvent.keyDown(screen.getByRole("tab", { name: en.sync.mapping.tabSettings }), { key: "Enter" });
    const enabled = screen.getByRole("switch", { name: en.sync.mapping.entityEnabled });
    expect(enabled).toBeChecked();
    expect(screen.getAllByRole("switch")).toHaveLength(1);
    if (readonly) {
      expect(enabled).toBeDisabled();
      expect(api.update).not.toHaveBeenCalled();
    } else {
      fireEvent.click(enabled);
      expect(enabled).not.toBeChecked();
      fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
      await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
      expect(api.update).toHaveBeenCalledWith(configured.id, {
        name: configured.name, direction: configured.direction, conflict_mode: configured.conflict_mode,
        entity_mappings: saved.entity_mappings,
      });
      for (const entity of api.update.mock.calls[0]?.[1].entity_mappings ?? []) {
        for (const key of ["auto_sync_enabled", "dry_run_mode", "verbose_logging"]) expect(entity).not.toHaveProperty(key);
      }
      await screen.findByRole("heading", { name: "Inventory pull v2" });
      expect(screen.getByRole("switch", { name: en.sync.mapping.entityEnabled })).not.toBeChecked();
    }
  });

  function expectPageOwner(editor = true) {
    expect(document.querySelectorAll('[data-slot="page-layout"]')).toHaveLength(0);
    expect(document.querySelectorAll('[data-slot="entity-editor-page"]')).toHaveLength(
      editor ? 1 : 0,
    );
    expect(screen.getAllByRole("heading", { level: 1 })).toHaveLength(1);
  }

  it("discards the complete authoring draft on return to immutable detail and reopening edit", async () => {
    api.get.mockResolvedValue(configured);
    renderEditor("/inventory/sync/mappings/mapping-1/readonly");
    await screen.findByRole("heading", { name: "Inventory pull v1" });
    fireEvent.click(screen.getByRole("link", { name: en.edit }));
    fireEvent.change(await screen.findByRole("textbox", { name: /configuration name/i }), { target: { value: "Unsaved name" } });
    fireEvent.click(screen.getByRole("combobox", { name: /direction/i }));
    fireEvent.click(screen.getByRole("option", { name: en.sync.mapping.directionPush }));
    fireEvent.click(screen.getByRole("combobox", { name: /conflict mode/i }));
    fireEvent.click(screen.getByRole("option", { name: en.sync.mapping.conflictTargetWins }));
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    fireEvent.change(screen.getByRole("textbox", { name: /field path/i }), { target: { value: "unsaved.field" } });
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    await screen.findByRole("alertdialog");
    fireEvent.click(screen.getByRole("button", { name: en.entityEditor.discard }));
    await screen.findByRole("link", { name: en.edit });
    expect(screen.getByRole("heading", { name: "Inventory pull v1" })).toBeInTheDocument();
    expect(screen.getByText(en.sync.mapping.directionPull, { selector: "dd" })).toBeInTheDocument();
    expect(screen.getByText(en.sync.mapping.conflictSourceWins, { selector: "dd" })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    expect(screen.getByRole("textbox", { name: /field path/i })).toHaveValue("name");
    fireEvent.click(screen.getByRole("link", { name: en.edit }));
    expect(await screen.findByRole("textbox", { name: /configuration name/i })).toHaveValue("Inventory pull");
    expect(screen.getByRole("combobox", { name: /direction/i })).toHaveTextContent(en.sync.mapping.directionPull);
    expect(screen.getByRole("combobox", { name: /conflict mode/i })).toHaveTextContent(en.sync.mapping.conflictSourceWins);
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    expect(screen.getByRole("textbox", { name: /field path/i })).toHaveValue("name");
    expect(api.update).not.toHaveBeenCalled();
  });

  it("does not expose an authoring draft after permission loss or restore it when permission returns", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    function PermissionHarness() {
      const [allowed, setAllowed] = useState(true);
      return <PermissionsContext.Provider value={{ can: () => allowed, canAny: () => allowed, hasRole: () => false, roles: [], userId: null, scopeKey: `test:allowed:${String(allowed)}`, isAdmin: allowed }}>
        <button onClick={() => setAllowed(value => !value)}>Toggle permission</button>
        <SyncMappingEditor />
      </PermissionsContext.Provider>;
    }
    render(<QueryClientProvider client={client}><MemoryRouter initialEntries={["/inventory/sync/mappings/mapping-1/edit"]}>
      <Routes><Route path="/inventory/sync/mappings/:id/:mode" element={<PermissionHarness />} /></Routes>
    </MemoryRouter></QueryClientProvider>);
    fireEvent.change(await screen.findByRole("textbox", { name: /configuration name/i }), { target: { value: "Unauthorized draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Toggle permission" }));
    expect(await screen.findByRole("heading", { name: "Inventory pull v1" })).toBeInTheDocument();
    expect(screen.queryByRole("textbox", { name: /configuration name/i })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Toggle permission" }));
    expect(await screen.findByRole("textbox", { name: /configuration name/i })).toHaveValue("Inventory pull");
  });

  it("resets draft for another mapping id without wiping edits on a same-id query refresh", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    api.get.mockImplementation((id: string) => Promise.resolve(id === "mapping-2" ? { ...config, id, name: "Other mapping" } : config));
    function RouteHarness() {
      const navigate = useNavigate();
      return <><button onClick={() => navigate("/inventory/sync/mappings/mapping-2/edit")}>Other mapping</button><SyncMappingEditor /></>;
    }
    render(<QueryClientProvider client={client}><AllPermissions><MemoryRouter initialEntries={["/inventory/sync/mappings/mapping-1/edit"]}>
      <Routes><Route path="/inventory/sync/mappings/:id/:mode" element={<RouteHarness />} /></Routes>
    </MemoryRouter></AllPermissions></QueryClientProvider>);
    fireEvent.change(await screen.findByRole("textbox", { name: /configuration name/i }), { target: { value: "Keep valid edits" } });
    act(() => client.setQueryData(mappingConfigurationQueryKey("mapping-1", "test:allow-all"), { ...config, name: "Refreshed server name" }));
    expect(screen.getByRole("textbox", { name: /configuration name/i })).toHaveValue("Keep valid edits");
    fireEvent.click(screen.getByRole("button", { name: "Other mapping" }));
    expect(await screen.findByRole("heading", { name: "Other mapping v1" })).toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: /configuration name/i })).toHaveValue("Other mapping");
    expect(api.update).not.toHaveBeenCalled();
  });

  it("clears a discarded draft even when history returns to the same authoring identity", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(<QueryClientProvider client={client}><AllPermissions>
      <MemoryRouter initialEntries={["/inventory/sync/mappings/mapping-1/edit?context=list", "/inventory/sync/mappings/mapping-1/edit?context=detail"]} initialIndex={1}>
        <Routes><Route path="/inventory/sync/mappings/:id/:mode" element={<SyncMappingEditor />} /></Routes>
      </MemoryRouter>
    </AllPermissions></QueryClientProvider>);
    fireEvent.change(await screen.findByRole("textbox", { name: /configuration name/i }), { target: { value: "Discard this draft" } });
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    await screen.findByRole("alertdialog");
    fireEvent.click(screen.getByRole("button", { name: en.entityEditor.discard }));
    await waitFor(() => expect(screen.getByRole("textbox", { name: /configuration name/i })).toHaveValue("Inventory pull"));
    expect(api.update).not.toHaveBeenCalled();
  });

  it("owns editor chrome and back navigation while configuration is pending", () => {
    api.get.mockReturnValue(new Promise(() => {}));
    renderEditor();
    expectPageOwner();
    expect(screen.queryByRole("button", { name: /save as/i })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: en.sync.mapping.backToList }));
    expect(screen.getByRole("heading", { name: "Mapping list" })).toBeInTheDocument();
  });

  it("retains one editor owner through load failure, retry and loaded editor", async () => {
    api.get.mockRejectedValueOnce(new Error("private backend detail")).mockResolvedValue(config);
    renderEditor();
    await screen.findByText(en.sync.mapping.loadConfigError);
    expectPageOwner();
    expect(screen.queryByText("private backend detail")).not.toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: en.sync.mapping.backToList })).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await screen.findByRole("textbox", { name: /configuration name/i });
    expectPageOwner();
  });

  it.each(["404", "empty"])("owns editor chrome for a missing configuration (%s)", async (kind) => {
    if (kind === "404") api.get.mockRejectedValue(new ApiError({ status: 404, message: "private missing detail" }));
    else api.get.mockResolvedValue(null);
    renderEditor();
    await screen.findByRole("alert");
    expectPageOwner();
    expect(screen.getByText(en.notFound.title)).toBeInTheDocument();
    expect(screen.queryByText(/returned an object instead of string/)).not.toBeInTheDocument();
    expect(screen.queryByRole("textbox", { name: /configuration name/i })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /save as/i })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: en.sync.mapping.backToList }));
    expect(screen.getByRole("heading", { name: "Mapping list" })).toBeInTheDocument();
  });

  it("shows immutable mapping identity as definitions, with a read-only field tree", async () => {
    api.get.mockResolvedValue({ ...configured, is_latest: false });
    renderEditor("/inventory/sync/mappings/mapping-1/readonly?context=inventory#fields");
    await screen.findByRole("heading", { level: 1, name: "Inventory pull v1" });
    expect(screen.getAllByRole("heading", { level: 1 })).toHaveLength(1);
    expectPageOwner(false);
    expect(screen.getByText("provider-1", { selector: "dd" })).toBeInTheDocument();
    expect(screen.getByText(en.sync.mapping.targetLocalInventory, { selector: "dd" })).toBeInTheDocument();
    expect(screen.queryByRole("textbox", { name: /configuration name/i })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /save as/i })).not.toBeInTheDocument();
    expect(screen.getByRole("link", { name: en.sync.mapping.editLatest })).toHaveAttribute("href", "/inventory/sync/mappings/mapping-1/edit?context=inventory#fields");
    expect(screen.getByRole("link", { name: en.sync.mapping.backToList })).toHaveAttribute("href", "/inventory/sync/mappings?context=inventory#fields");
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    expect(await screen.findByRole("tab", { name: en.sync.mapping.tabPreview })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: en.sync.mapping.addEntity })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("link", { name: en.sync.mapping.backToList }));
    expect(await screen.findByRole("heading", { name: "Mapping list" })).toBeInTheDocument();
    expect(api.update).not.toHaveBeenCalled();
  });

  it("uses read-only detail for an edit URL without update permission", async () => {
    renderEditor(undefined, { can: () => false, canAny: () => false, hasRole: () => false, roles: [], userId: null, scopeKey: "test:deny", isAdmin: false });
    await screen.findByRole("heading", { level: 1, name: "Inventory pull v1" });
    expect(screen.getByText("provider-1", { selector: "dd" })).toBeInTheDocument();
    expect(screen.queryByRole("textbox", { name: /configuration name/i })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: en.sync.mapping.addEntity })).not.toBeInTheDocument();
    expect(screen.queryByRole("link", { name: en.sync.mapping.editLatest })).not.toBeInTheDocument();
    expect(api.update).not.toHaveBeenCalled();
  });

  it("exposes configuration and field sections with one page heading", async () => {
    renderEditor();
    await screen.findByRole("heading", { level: 1, name: "Inventory pull v1" });
    expect(screen.getAllByRole("heading", { level: 1 })).toHaveLength(1);
    expect(screen.getByRole("heading", { level: 2, name: en.sync.mapping.stepConfig })).toBeInTheDocument();
    expect(screen.getByRole("heading", { level: 2, name: en.sync.mapping.stepFields })).toBeInTheDocument();
  });

  it("allows cancel on a clean editor and confirms discard on a dirty editor", async () => {
    renderEditor();
    const name = await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.change(name, { target: { value: "Changed mapping" } });
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    expect(await screen.findByRole("alertdialog")).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "Mapping list" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: en.entityEditor.continueEditing }));
    expect(name).toHaveValue("Changed mapping");
    fireEvent.change(name, { target: { value: config.name } });
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    expect(await screen.findByRole("heading", { name: "Mapping list" })).toBeInTheDocument();
    expect(api.update).not.toHaveBeenCalled();
  });

  it("disables invalid saves and submits the versioned payload once", async () => {
    renderEditor();
    const name = await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.change(name, { target: { value: " " } });
    expect(screen.getByRole("button", { name: /save as v2/i })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    expect(api.update).not.toHaveBeenCalled();
    fireEvent.change(name, { target: { value: "Updated mapping" } });
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
    expect(api.update).toHaveBeenCalledWith(config.id, {
      name: "Updated mapping", direction: "pull", conflict_mode: "source_wins", entity_mappings: [],
    });
  });

  it("requires a provider on the create route", () => {
    renderEditor("/inventory/sync/mappings/new");
    expect(screen.getByRole("button", { name: en.save })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: en.save }));
    expect(api.create).not.toHaveBeenCalled();
  });

  it("guards non-name changes on the create route", async () => {
    renderEditor("/inventory/sync/mappings/new");
    fireEvent.click(screen.getByRole("combobox", { name: /direction/i }));
    fireEvent.click(screen.getByRole("option", { name: en.sync.mapping.directionPush }));
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    expect(await screen.findByRole("alertdialog")).toBeInTheDocument();
    expect(api.create).not.toHaveBeenCalled();
  });

  it("keeps the pending save disabled and does not submit twice", async () => {
    const saved = { ...config, name: "Pending mapping", id: "mapping-2", version: 2 };
    api.get.mockResolvedValueOnce(config).mockResolvedValue(saved);
    let resolveSave!: (saved: MappingConfiguration) => void;
    api.update.mockReturnValue(new Promise<MappingConfiguration>(resolve => { resolveSave = resolve; }));
    renderEditor();
    const name = await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.change(name, { target: { value: "Pending mapping" } });
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.getByRole("button", { name: /save as v2/i })).toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    expect(api.update).toHaveBeenCalledTimes(1);
    act(() => { resolveSave(saved); });
    expect(await screen.findByRole("heading", { level: 1, name: "Pending mapping v2" }, { timeout: 1000 })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /save as v3/i })).toBeEnabled();
    fireEvent.change(screen.getByRole("textbox", { name: /configuration name/i }), { target: { value: "Next edit" } });
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    expect(await screen.findByRole("alertdialog")).toBeInTheDocument();
  });

  it("locks every draft editing surface before a deferred save resolves and unlocks the saved version", async () => {
    const current = configured;
    const saved = { ...current, name: "Snapshot A", id: "mapping-2", version: 2 };
    api.get.mockResolvedValueOnce(current).mockResolvedValue(saved);
    let resolveSave!: (saved: MappingConfiguration) => void;
    api.update.mockReturnValue(new Promise<MappingConfiguration>(resolve => { resolveSave = resolve; }));
    renderEditor();
    const name = await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    const operator = screen.getByRole("combobox", { name: /operator.*forward/i });
    const field = screen.getByRole("textbox", { name: /field path/i });
    fireEvent.change(name, { target: { value: "Snapshot A" } });
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
    expect(name).toBeDisabled();
    expect(operator).toBeDisabled();
    expect(field).toBeDisabled();
    expect(screen.getByRole("combobox", { name: /direction/i })).toBeDisabled();
    expect(screen.queryByRole("button", { name: /add entity/i })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /add field/i })).not.toBeInTheDocument();
    fireEvent.change(name, { target: { value: "Discarded B" } });
    fireEvent.change(field, { target: { value: "discarded.field" } });
    fireEvent.click(operator);
    expect(name).toHaveValue("Snapshot A");
    expect(field).toHaveValue("name");
    expect(operator).toHaveAttribute("aria-expanded", "false");
    const settingsTab = screen.getByRole("tab", { name: en.sync.mapping.tabSettings });
    fireEvent.keyDown(settingsTab, { key: "Enter" });
    for (const control of screen.getAllByRole("switch")) expect(control).toBeDisabled();
    expect(api.update).toHaveBeenCalledWith(current.id, {
      name: "Snapshot A", direction: "pull", conflict_mode: "source_wins", entity_mappings: current.entity_mappings,
    });
    act(() => { resolveSave(saved); });
    await screen.findByRole("heading", { name: "Snapshot A v2" });
    const savedName = screen.getByRole("textbox", { name: /configuration name/i });
    expect(savedName).toBeEnabled();
    for (const control of screen.getAllByRole("switch")) expect(control).toBeEnabled();
    expect(screen.getByRole("button", { name: /add entity/i })).toBeEnabled();
    expect(screen.getByRole("button", { name: /save as v3/i })).toBeEnabled();
    fireEvent.change(savedName, { target: { value: "Next edit" } });
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    expect(await screen.findByRole("alertdialog")).toBeInTheDocument();
  });

  it("unlocks after a rejected save without discarding the dirty draft or bypassing validation", async () => {
    let rejectSave!: (error: Error) => void;
    api.update.mockReturnValue(new Promise<MappingConfiguration>((_resolve, reject) => { rejectSave = reject; }));
    renderEditor();
    const name = await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.change(name, { target: { value: "Retained draft" } });
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
    expect(name).toBeDisabled();
    act(() => { rejectSave(new Error("Save rejected")); });
    await waitFor(() => expect(name).toBeEnabled());
    expect(name).toHaveValue("Retained draft");
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    expect(await screen.findByRole("alertdialog")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: en.entityEditor.continueEditing }));
    fireEvent.change(name, { target: { value: " " } });
    expect(screen.getByRole("button", { name: /save as v2/i })).toBeDisabled();
    expect(api.update).toHaveBeenCalledTimes(1);
  });

  it("fences an operator suggestion callback started before the pending save", async () => {
    const saved = { ...configured, id: "mapping-2", version: 2 };
    api.get.mockResolvedValueOnce(configured).mockResolvedValue(saved);
    let resolveSave!: (saved: MappingConfiguration) => void;
    let resolveSuggestion!: (result: { reverse_transform: { operator: "identity"; args: { field: string } } }) => void;
    api.update.mockReturnValue(new Promise<MappingConfiguration>(resolve => { resolveSave = resolve; }));
    api.suggest.mockReturnValue(new Promise(resolve => { resolveSuggestion = resolve; }));
    renderEditor();
    await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    fireEvent.click(screen.getByRole("button", { name: en.sync.mapping.suggestReverse }));
    await waitFor(() => expect(api.suggest).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
    await act(async () => {
      resolveSuggestion({ reverse_transform: { operator: "identity", args: { field: "late.field" } } });
      await api.suggest.mock.results[0]?.value;
    });
    expect(screen.queryByRole("combobox", { name: /operator.*reverse/i })).not.toBeInTheDocument();
    expect(api.update).toHaveBeenCalledWith(configured.id, {
      name: configured.name, direction: "pull", conflict_mode: "source_wins", entity_mappings: configured.entity_mappings,
    });
    act(() => { resolveSave(saved); });
    await screen.findByRole("heading", { name: "Inventory pull v2" });
    expect(screen.queryByRole("button", { name: en.sync.mapping.clearReverse })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: en.sync.mapping.suggestReverse })).toBeEnabled();
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
  });

  it.each([false, true])("rejects a deferred reverse suggestion after same-identity discard (expression unmounted: %s)", async unmountExpression => {
    api.get.mockResolvedValue(configured);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(<QueryClientProvider client={client}><AllPermissions>
      <MemoryRouter initialEntries={["/inventory/sync/mappings/mapping-1/edit?context=list", "/inventory/sync/mappings/mapping-1/edit?context=detail"]} initialIndex={1}>
        <Routes><Route path="/inventory/sync/mappings/:id/:mode" element={<SyncMappingEditor />} /></Routes>
      </MemoryRouter>
    </AllPermissions></QueryClientProvider>);
    let resolveSuggestion!: (result: { reverse_transform: { operator: "identity"; args: { field: string } } }) => void;
    const suggestion = new Promise(resolve => { resolveSuggestion = resolve; });
    api.suggest.mockReturnValueOnce(suggestion);
    const name = await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    fireEvent.click(screen.getByRole("button", { name: en.sync.mapping.suggestReverse }));
    await waitFor(() => expect(api.suggest).toHaveBeenCalledTimes(1));
    if (unmountExpression) fireEvent.keyDown(screen.getByRole("tab", { name: en.sync.mapping.tabSettings }), { key: "Enter" });
    fireEvent.change(name, { target: { value: "Discarded edit" } });
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    await screen.findByRole("alertdialog");
    fireEvent.click(screen.getByRole("button", { name: en.entityEditor.discard }));
    expect(screen.getByRole("textbox", { name: /configuration name/i })).toHaveValue(configured.name);
    await act(async () => {
      resolveSuggestion({ reverse_transform: { operator: "identity", args: { field: "discarded.result" } } });
      await suggestion;
    });
    if (unmountExpression) fireEvent.keyDown(screen.getByRole("tab", { name: en.sync.mapping.tabExpression }), { key: "Enter" });
    expect(screen.queryByRole("button", { name: en.sync.mapping.clearReverse })).not.toBeInTheDocument();
    await waitFor(() => expect(screen.getByRole("button", { name: en.sync.mapping.suggestReverse })).toBeEnabled());
    fireEvent.click(screen.getByRole("button", { name: en.cancel }));
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    api.suggest.mockResolvedValue({ reverse_transform: { operator: "identity", args: { field: "fresh.result" } } });
    fireEvent.click(screen.getByRole("button", { name: en.sync.mapping.suggestReverse }));
    await screen.findByRole("button", { name: en.sync.mapping.clearReverse });
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
    expect(api.update.mock.calls[0]?.[1]).toMatchObject({ name: configured.name, entity_mappings: [{
      field_mappings: [{ reverse_transform: { operator: "identity", args: { field: "fresh.result" } } }],
    }] });
  });

  it.each([["success", false], ["success", true], ["failure", false], ["failure", true]] as const)("rejects a stale authoring callback after save %s (expression unmounted: %s)", async (outcome, unmountExpression) => {
    const saved = { ...configured, name: "Saved A", id: "mapping-2", version: 2 };
    api.get.mockResolvedValueOnce(configured).mockResolvedValue(outcome === "success" ? saved : configured);
    let resolveSave!: (saved: MappingConfiguration) => void;
    let rejectSave!: (error: Error) => void;
    let resolveSuggestion!: (result: { reverse_transform: { operator: "identity"; args: { field: string } } }) => void;
    api.update.mockReturnValueOnce(new Promise<MappingConfiguration>((resolve, reject) => { resolveSave = resolve; rejectSave = reject; }));
    const suggestion = new Promise(resolve => { resolveSuggestion = resolve; });
    api.suggest.mockReturnValue(suggestion);
    renderEditor();
    const name = await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    fireEvent.click(screen.getByRole("button", { name: en.sync.mapping.suggestReverse }));
    await waitFor(() => expect(api.suggest).toHaveBeenCalledTimes(1));
    if (unmountExpression) {
      fireEvent.keyDown(screen.getByRole("tab", { name: en.sync.mapping.tabSettings }), { key: "Enter" });
      expect(screen.queryByRole("combobox", { name: /operator.*forward/i })).not.toBeInTheDocument();
    }
    fireEvent.change(name, { target: { value: "Saved A" } });
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
    if (outcome === "success") {
      act(() => { resolveSave(saved); });
      await screen.findByRole("heading", { name: "Saved A v2" });
    } else {
      act(() => { rejectSave(new Error("Save rejected")); });
    }
    await waitFor(() => expect(name).toBeEnabled());
    await act(async () => {
      resolveSuggestion({ reverse_transform: { operator: "identity", args: { field: "stale.field" } } });
      await suggestion;
    });
    expect(screen.getByRole("heading", { name: outcome === "success" ? "Saved A v2" : "Saved A v1" })).toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: /configuration name/i })).toHaveValue("Saved A");
    fireEvent.keyDown(screen.getByRole("tab", { name: en.sync.mapping.tabExpression }), { key: "Enter" });
    expect(screen.queryByRole("button", { name: en.sync.mapping.clearReverse })).not.toBeInTheDocument();
    await waitFor(() => expect(screen.getByRole("button", { name: en.sync.mapping.suggestReverse })).toBeEnabled());
    api.suggest.mockResolvedValue({ reverse_transform: { operator: "identity", args: { field: "current.field" } } });
    fireEvent.click(screen.getByRole("button", { name: en.sync.mapping.suggestReverse }));
    fireEvent.click(await screen.findByRole("button", { name: en.sync.mapping.clearReverse }));
    expect(screen.getByRole("textbox", { name: /configuration name/i })).toHaveValue("Saved A");
    const nextVersion = outcome === "success" ? 3 : 2;
    const next = { ...saved, id: "mapping-next", version: nextVersion };
    api.update.mockResolvedValue(next);
    api.get.mockResolvedValue(next);
    fireEvent.click(screen.getByRole("button", { name: new RegExp(`save as v${nextVersion}`, "i") }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(2));
    expect(api.update).toHaveBeenLastCalledWith(outcome === "success" ? saved.id : configured.id, {
      name: "Saved A", direction: "pull", conflict_mode: "source_wins", entity_mappings: configured.entity_mappings,
    });
    await screen.findByRole("heading", { name: `Saved A v${nextVersion}` });
  });

  it("uses the same pending lock for creation and unlocks the created version", async () => {
    api.providers.mockResolvedValue({ items: [{ id: "provider-1", providerId: "netbox", name: "Provider", config: {}, enabled: true, secretFields: [] }], total: 1 });
    const saved = { ...config, name: "Created A" };
    api.get.mockResolvedValue(saved);
    let resolveSave!: (saved: MappingConfiguration) => void;
    api.create.mockReturnValue(new Promise<MappingConfiguration>(resolve => { resolveSave = resolve; }));
    renderEditor("/inventory/sync/mappings/new");
    const name = screen.getByRole("textbox", { name: /configuration name/i });
    await waitFor(() => expect(screen.getByRole("button", { name: en.save })).toBeEnabled());
    fireEvent.change(name, { target: { value: "Created A" } });
    fireEvent.click(screen.getByRole("button", { name: en.save }));
    await waitFor(() => expect(api.create).toHaveBeenCalledTimes(1));
    expect(name).toBeDisabled();
    expect(screen.getByRole("combobox", { name: /provider/i })).toBeDisabled();
    fireEvent.change(name, { target: { value: "Attempted B" } });
    expect(name).toHaveValue("Created A");
    expect(api.create).toHaveBeenCalledWith({ logical_id: expect.any(String), name: "Created A", provider_id: "provider-1",
      target: { kind: "local_inventory" }, direction: "pull", conflict_mode: "source_wins", entity_mappings: [] });
    act(() => { resolveSave(saved); });
    await screen.findByRole("heading", { name: "Created A v1" });
    expect(name).toBeEnabled();
    expect(screen.getByRole("button", { name: /save as v2/i })).toBeEnabled();
  });

  it.each(["identity", "lookup", "trim"] as const)("locks the already-open %s argument/picker surface during saving", async operator => {
    const current: MappingConfiguration = { ...configured, entity_mappings: configured.entity_mappings.map(entity => ({
      ...entity, field_mappings: entity.field_mappings.map(field => ({ ...field,
        forward_transform: { operator, args: operator === "lookup" ? { key_field: "name", table: [] } : { field: "name" } },
      })),
    })) };
    const saved = { ...current, id: "mapping-2", version: 2 };
    api.get.mockResolvedValueOnce(current).mockResolvedValue(saved);
    let resolveSave!: (saved: MappingConfiguration) => void;
    api.update.mockReturnValue(new Promise<MappingConfiguration>(resolve => { resolveSave = resolve; }));
    renderEditor();
    await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.click(screen.getByRole("treeitem", { name: /name/ }));
    if (operator === "lookup") {
      fireEvent.click(screen.getByRole("button", { name: en.sync.mapping.args.pasteCsv }));
      expect(screen.getByPlaceholderText(/active,active/)).toBeEnabled();
    } else {
      fireEvent.click(screen.getByRole("combobox", { name: operator === "identity" ? /field path/i : /operator.*forward/i }));
      expect(screen.getByPlaceholderText(operator === "identity" ? en.sync.mapping.args.fieldSuggestions : en.sync.mapping.operatorPickerPlaceholder)).toBeInTheDocument();
    }
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
    if (operator === "lookup") {
      expect(screen.getByPlaceholderText(/active,active/)).toBeDisabled();
      expect(screen.getByRole("button", { name: en.sync.mapping.args.applyCSV })).toBeDisabled();
    } else {
      expect(screen.queryByPlaceholderText(operator === "identity" ? en.sync.mapping.args.fieldSuggestions : en.sync.mapping.operatorPickerPlaceholder)).not.toBeInTheDocument();
      expect(screen.getByRole("combobox", { name: operator === "identity" ? /field path/i : /operator.*forward/i })).toBeDisabled();
    }
    act(() => { resolveSave(saved); });
    await screen.findByRole("heading", { name: "Inventory pull v2" });
    if (operator === "lookup") {
      fireEvent.click(screen.getByRole("button", { name: en.sync.mapping.args.pasteCsv }));
      expect(screen.getByPlaceholderText(/active,active/)).toBeEnabled();
      expect(screen.getByRole("button", { name: en.sync.mapping.args.applyCSV })).toBeEnabled();
    } else {
      expect(screen.getByRole("combobox", { name: operator === "identity" ? /field path/i : /operator.*forward/i })).toBeEnabled();
    }
  });

  it("offers no save on archived versions and shows immutable configuration values", async () => {
    api.get.mockResolvedValue({ ...config, is_latest: false });
    renderEditor("/inventory/sync/mappings/mapping-1/readonly");
    await screen.findByRole("heading", { level: 1, name: "Inventory pull v1" });
    expect(screen.getByText("provider-1", { selector: "dd" })).toBeInTheDocument();
    expect(screen.queryByRole("textbox", { name: /configuration name/i })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /save as/i })).not.toBeInTheDocument();
    expect(screen.getByRole("link", { name: en.sync.mapping.editLatest })).toBeInTheDocument();
  });

  it("opens the version-conflict dialog from the API conflict payload", async () => {
    api.get.mockResolvedValue(configured);
    api.update.mockRejectedValue(new ApiError({
      status: 409,
      message: "Value already exists",
      details: { latest_version: 4, latest_id: "mapping-4", saved_by: "operator", saved_at: "2026-11-16T09:30:00Z" },
    }));
    renderEditor();
    await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await screen.findByRole("heading", { name: en.sync.mapping.conflictTitle });
    expect(screen.getByRole("button", { name: /view changes in v4/i })).toBeInTheDocument();
    expect(notify).not.toHaveBeenCalledWith("error", en.sync.mapping.saveFailed);
  });

  it("reports a conflict without a version payload as a failed save instead of throwing", async () => {
    api.get.mockResolvedValue(configured);
    api.update.mockRejectedValue(new ApiError({ status: 409, message: "Value already exists" }));
    renderEditor();
    await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(notify).toHaveBeenCalledWith("error", en.sync.mapping.saveFailed));
    expect(screen.queryByRole("heading", { name: en.sync.mapping.conflictTitle })).not.toBeInTheDocument();
  });
});

function sourceCatalogueFixture(overrides: Record<string, unknown> = {}) {
  return {
    coverage: "complete",
    ruleApplied: false,
    resources: [{ entity: "dcim.devices", operations: ["read_page"], unmappedOperations: [], fields: [
      { name: "name", value: { kind: "scalar", scalar: "text" }, required: true, nullable: false, readOnly: false, unit: undefined, description: "" },
      { name: "status.value", value: { kind: "scalar", scalar: "text" }, required: false, nullable: true, readOnly: false, unit: undefined, description: "" },
      { name: "primary_ip4.address", value: { kind: "relation", target: "ipam.ip-addresses", cardinality: "one" }, required: false, nullable: true, readOnly: true, unit: undefined, description: "" },
      { name: "serial", value: { kind: "scalar", scalar: "text" }, required: false, nullable: true, readOnly: false, unit: undefined, description: "" },
    ] }],
    capabilities: [{ entity: "dcim.devices", operations: ["read_page"], fields: ["name", "status", "primary_ip4"] }],
    ...overrides,
  };
}

describe("SyncMappingEditor source catalogue consumer", () => {
  it("updates the create mapping hint from the current forward draft without gating Save", async () => {
    const target = "piping.inventory.site";
    const field = configured.entity_mappings[0]!.field_mappings[0]!;
    api.get.mockResolvedValue({
      ...config,
      entity_mappings: [{
        id: "site", source_entity: "dcim.sites", target_entity: target, enabled: true,
        field_mappings: [{
          ...field, source_field: "shipping_address", target_field: "physical_address",
          forward_transform: { operator: "literal", args: { value: "Address" } },
        }],
      }, {
        id: "disabled-other-site", source_entity: "other.sites", target_entity: target, enabled: false,
        field_mappings: [{ ...field, id: "other-field", target_field: "shipping_address" }],
      }],
    });
    api.nativeResource.mockResolvedValue({
      resources: [{
        sourceEntity: "dcim.sites", targetEntity: target,
        fields: [
          { name: "physical_address", fieldType: "text", required: true },
          { name: "shipping_address", fieldType: "text", required: true },
          { name: "tags", fieldType: "textarray", required: false },
          { name: "region", fieldType: "uuid", required: false },
        ],
      }],
    });
    const source = sourceCatalogueFixture();
    api.sourceCatalogue.mockResolvedValue({
      ...source,
      resources: [{ ...source.resources[0], entity: "dcim.sites" }],
      capabilities: [{ entity: "dcim.sites", operations: ["read_page"], fields: ["name"] }],
    });
    renderEditor();
    const name = await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.change(name, { target: { value: "Site rule draft" } });
    const hint = `Cannot create a new object of type ${target} until these fields are mapped: shipping_address.`;
    expect(await screen.findByText(hint)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /save as v2/i })).toBeEnabled();

    const direction = screen.getByRole("combobox", { name: en.sync.mapping.directionLabel });
    fireEvent.click(direction);
    fireEvent.click(screen.getByRole("option", { name: en.sync.mapping.directionPush }));
    expect(screen.queryByText(hint)).not.toBeInTheDocument();
    fireEvent.click(direction);
    fireEvent.click(screen.getByRole("option", { name: en.sync.mapping.directionBidirectional }));
    expect(await screen.findByText(hint)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("treeitem", { name: "dcim.sites" }));
    fireEvent.change(screen.getByLabelText(/source field/i), {
      target: { value: "name" },
    });
    fireEvent.change(screen.getByLabelText(/target field/i), {
      target: { value: "shipping_address" },
    });
    const addField = screen.getAllByRole("button", { name: en.sync.mapping.addField })
      .find((button) => button.textContent?.includes(en.sync.mapping.addField))!;
    await waitFor(() => expect(addField).toBeEnabled());
    fireEvent.click(addField);
    expect(screen.queryByText(hint)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /save as v2/i })).toBeEnabled();
    expect(api.update).not.toHaveBeenCalled();
  });

  it("does not count a disabled field or retain the create mapping hint after a denied refresh", async () => {
    const entity = configured.entity_mappings[0]!;
    api.get.mockResolvedValue({
      ...configured, entity_mappings: [{
        ...entity, field_mappings: [{ ...entity.field_mappings[0]!, enabled: false }],
      }],
    });
    const { client } = renderEditor();
    fireEvent.change(await screen.findByRole("textbox", { name: /configuration name/i }), {
      target: { value: "Rule with unknown requirements" },
    });
    expect(await screen.findByText(
      "Cannot create a new object of type Devices until these fields are mapped: name.",
    )).toBeInTheDocument();
    api.nativeResource.mockRejectedValue(new ApiError({ status: 403, message: "forbidden" }));
    await client.refetchQueries({ queryKey: ["sync", "local-inventory-resources"] });
    expect(await screen.findByText(
      "Could not check which fields are required to create a new object of type Devices.",
    )).toBeInTheDocument();
    expect(screen.queryByText(/Cannot create a new object/)).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));
    await waitFor(() => expect(api.update).toHaveBeenCalledTimes(1));
  });

  it("hides cached native fields and models when only object read remains", async () => {
    api.get.mockResolvedValue({
      ...configured, entity_mappings: [{ ...configured.entity_mappings[0]!, field_mappings: [] }],
    });
    const principal: CurrentUser = {
      id: "editor", username: "editor", email: "editor@example.test", roles: ["inventory-editor"],
      capabilities: [
        { action: "READ", resourceType: "INVENTORY" },
        { action: "UPDATE", resourceType: "INVENTORY" },
      ],
    };
    const collectionRead = { action: "READ", resourceType: "INVENTORY" } as const;
    const canReadCollection = buildPermissions({
      ...principal, uiCapabilities: [collectionRead],
    });
    const canReadObject = buildPermissions({
      ...principal, uiCapabilities: [],
    });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
    const { setPermissions } = renderEditor(undefined, canReadCollection, client);
    const name = await screen.findByRole("textbox", { name: /configuration name/i });
    fireEvent.change(name, { target: { value: "Unsaved rule" } });
    const hint = /Cannot create a new object of type Devices.*name/;
    expect(await screen.findByText(hint)).toBeInTheDocument();

    fireEvent.click(screen.getAllByRole("button", { name: en.sync.mapping.addEntity })[0]!);
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByRole("combobox", { name: /target entity/i })).toBeEnabled();
    setPermissions(canReadObject);

    expect(screen.queryByText(hint)).not.toBeInTheDocument();
    expect(screen.getByText(/Could not check which fields are required/)).toBeInTheDocument();
    expect(within(dialog).getByText(en.sync.mapping.catalogLoadFailed)).toBeInTheDocument();
    expect(within(dialog).queryByRole("combobox", { name: /target entity/i })).not.toBeInTheDocument();
    expect(within(dialog).getByRole("button", { name: en.add })).toBeDisabled();
    fireEvent.click(within(dialog).getByRole("button", { name: en.cancel }));
    expect(name).toHaveValue("Unsaved rule");
    expect(await screen.findByRole("button", { name: /save as v2/i })).toBeEnabled();
  });

  it("proposes source fields from the provider catalogue and target fields from the native one", async () => {
    api.get.mockResolvedValue(configured);
    renderEditor();
    fireEvent.click(await screen.findByRole("treeitem", { name: "dcim.devices" }));
    const source = document.getElementById("sync-mapping-source-field-suggestions");
    const target = document.getElementById("sync-mapping-target-field-suggestions");
    await waitFor(() => {
      // Only granted roots are proposed; the declared-but-ungranted field is not.
      expect(Array.from(source?.querySelectorAll("option") ?? []).map(option => option.value))
        .toEqual(["name", "status.value", "primary_ip4.address"]);
    });
    expect(Array.from(target?.querySelectorAll("option") ?? []).map(option => option.value))
      .toEqual(["name", "status"]);
    // The declared source field facts are shown as text, not as a colour or a guess.
    fireEvent.change(document.getElementById("sync-mapping-source-field") as HTMLInputElement, {
      target: { value: "primary_ip4.address" },
    });
    expect(
      screen.getByText(
        /relation → ipam\.ip-addresses \(one\) · nullable · read-only/,
      ),
    ).toBeInTheDocument();
  });

  it("never derives the target path from the source path", async () => {
    api.get.mockResolvedValue(configured);
    renderEditor();
    fireEvent.click(await screen.findByRole("treeitem", { name: "dcim.devices" }));
    const source = document.getElementById("sync-mapping-source-field") as HTMLInputElement;
    const target = document.getElementById("sync-mapping-target-field") as HTMLInputElement;
    fireEvent.change(source, { target: { value: "primary_ip4.address" } });
    expect(target).toHaveValue("");
    const addField = screen
      .getAllByRole("button", { name: en.sync.mapping.addField })
      .find((button) => button.textContent?.includes(en.sync.mapping.addField))!;
    expect(addField).toBeDisabled();
    fireEvent.change(target, { target: { value: "primary_ip4_address" } });
    await waitFor(() => expect(addField).toBeEnabled());
  });


  it("resolves target fields from the saved target model, not from the source entity", async () => {
    // dcim.cables is not in the native catalogue; its target model is devices.
    const mapping: MappingConfiguration = { ...config, entity_mappings: [{
      id: "entity-cables", source_entity: "dcim.cables", target_entity: "Devices", enabled: true, field_mappings: [],
    }] };
    api.get.mockResolvedValue(mapping);
    api.nativeResource.mockResolvedValue({ resources: [
      { sourceEntity: "dcim.cables", targetEntity: "cables",
        fields: [{ name: "label", fieldType: "string", required: true }] },
      { sourceEntity: "dcim.devices", targetEntity: "Devices",
        fields: [{ name: "name", fieldType: "string", required: true }, { name: "status", fieldType: "string", required: false }] },
    ] });
    api.sourceCatalogue.mockResolvedValue({
      coverage: "complete", ruleApplied: false,
      resources: [{ entity: "dcim.cables", operations: ["read_page"], unmappedOperations: [], fields: [
        { name: "label", value: { kind: "scalar", scalar: "text" }, required: true, nullable: false, readOnly: false, unit: undefined, description: "" },
      ] }],
      capabilities: [{ entity: "dcim.cables", operations: ["read_page"], fields: ["label"] }],
    });

    renderEditor();
    fireEvent.click(await screen.findByRole("treeitem", { name: "dcim.cables" }));
    const target = document.getElementById("sync-mapping-target-field-suggestions");
    await waitFor(() => {
      expect(Array.from(target?.querySelectorAll("option") ?? []).map(option => option.value))
        .toEqual(["name", "status"]);
    });
    const source = document.getElementById("sync-mapping-source-field-suggestions");
    expect(Array.from(source?.querySelectorAll("option") ?? []).map(option => option.value))
      .toEqual(["label"]);
  });

  it("states unknown target metadata instead of falling back to the source catalogue", async () => {
    const mapping: MappingConfiguration = { ...config, entity_mappings: [{
      id: "entity-unknown", source_entity: "dcim.devices", target_entity: "not_a_native_model", enabled: true, field_mappings: [],
    }] };
    api.get.mockResolvedValue(mapping);

    renderEditor();
    fireEvent.click(await screen.findByRole("treeitem", { name: "dcim.devices" }));
    expect(await screen.findByText(en.sync.mapping.targetMetadataUnknown)).toBeInTheDocument();
    const target = document.getElementById("sync-mapping-target-field-suggestions");
    expect(Array.from(target?.querySelectorAll("option") ?? [])).toHaveLength(0);
  });

  it("refuses a declared field that the effective capability does not grant", async () => {
    api.get.mockResolvedValue(configured);
    renderEditor();
    fireEvent.click(await screen.findByRole("treeitem", { name: "dcim.devices" }));

    // "serial" is declared in metadata but not in the granted roots.
    fireEvent.change(document.getElementById("sync-mapping-source-field") as HTMLInputElement, {
      target: { value: "serial" },
    });
    fireEvent.change(document.getElementById("sync-mapping-target-field") as HTMLInputElement, {
      target: { value: "serial" },
    });
    expect(
      await screen.findByText(en.sync.mapping.sourceFieldNotPermitted.replace("{{field}}", "serial")),
    ).toBeInTheDocument();
    const addField = screen
      .getAllByRole("button", { name: en.sync.mapping.addField })
      .find((button) => button.textContent?.includes(en.sync.mapping.addField))!;
    expect(addField).toBeDisabled();
  });

  it("authorises a nested path whose root the capability grants", async () => {
    api.get.mockResolvedValue(configured);
    renderEditor();
    fireEvent.click(await screen.findByRole("treeitem", { name: "dcim.devices" }));

    fireEvent.change(document.getElementById("sync-mapping-source-field") as HTMLInputElement, {
      target: { value: "primary_ip4.address" },
    });
    fireEvent.change(document.getElementById("sync-mapping-target-field") as HTMLInputElement, {
      target: { value: "primary_ip4_address" },
    });
    const addField = screen
      .getAllByRole("button", { name: en.sync.mapping.addField })
      .find((button) => button.textContent?.includes(en.sync.mapping.addField))!;
    await waitFor(() => expect(addField).toBeEnabled());
    expect(screen.queryByText(en.sync.mapping.sourceFieldNotPermitted.replace("{{field}}", "primary_ip4")))
      .not.toBeInTheDocument();
  });

  it("does not treat a failed capability read as permission to author", async () => {
    api.get.mockResolvedValue(configured);
    api.sourceCatalogue.mockRejectedValue(new ApiError({ status: 403, message: "forbidden" }));
    renderEditor();
    fireEvent.click(await screen.findByRole("treeitem", { name: "dcim.devices" }));

    expect(await screen.findByText(en.sync.mapping.sourceCapabilityUnavailable)).toBeInTheDocument();
    fireEvent.change(document.getElementById("sync-mapping-source-field") as HTMLInputElement, {
      target: { value: "name" },
    });
    fireEvent.change(document.getElementById("sync-mapping-target-field") as HTMLInputElement, {
      target: { value: "name" },
    });
    const addField = screen
      .getAllByRole("button", { name: en.sync.mapping.addField })
      .find((button) => button.textContent?.includes(en.sync.mapping.addField))!;
    expect(addField).toBeDisabled();
  });

  it("renders one in-flight job as a singular sentence", async () => {
    api.get.mockResolvedValue({ ...configured, in_flight_job_count: 1 });
    renderEditor();
    expect(await screen.findByText("1 sync job is running on v1. Saving creates a new version; in-flight jobs continue."))
      .toBeInTheDocument();
  });

  it("does not promise a save in a read-only in-flight banner", async () => {
    api.get.mockResolvedValue({ ...configured, in_flight_job_count: 2 });
    renderEditor("/inventory/sync/mappings/mapping-1/readonly");
    expect(await screen.findByText("2 sync jobs are running on v1; in-flight jobs continue."))
      .toBeInTheDocument();
    expect(screen.queryByText(/Saving creates a new version/)).not.toBeInTheDocument();
  });
});

describe("SyncMappingEditor list origin", () => {
  it("returns to the scoped rules list that opened the editor, keeping filters and hash", async () => {
    renderEditor(
      `/inventory/sync/mappings/mapping-1/readonly?provider=${PROVIDER_ID}&ruleSearch=inv&ruleDirection=pull#fields`,
    );
    await screen.findByRole("heading", { level: 1, name: "Inventory pull v1" });

    const back = screen.getByRole("link", { name: en.sync.mapping.backToList });
    expect(back).toHaveAttribute(
      "href",
      `/inventory/sync/${PROVIDER_ID}/mappings?ruleSearch=inv&ruleDirection=pull#fields`,
    );
    expect(screen.getByRole("link", { name: /^edit$/i })).toHaveAttribute(
      "href",
      `/inventory/sync/mappings/mapping-1/edit?provider=${PROVIDER_ID}&ruleSearch=inv&ruleDirection=pull#fields`,
    );
    fireEvent.click(back);
    expect(screen.getByRole("heading", { name: "Mapping list" })).toBeInTheDocument();
  });

  it("does not build a list path from a provider value that is not a sync id", async () => {
    renderEditor("/inventory/sync/mappings/mapping-1/readonly?provider=..%2F..%2Fevil&context=list");
    await screen.findByRole("heading", { level: 1, name: "Inventory pull v1" });

    const back = screen.getByRole("link", { name: en.sync.mapping.backToList });
    expect(back).toHaveAttribute("href", "/inventory/sync/mappings?provider=..%2F..%2Fevil&context=list");
    expect(back.getAttribute("href")).not.toContain("/inventory/sync/../");
  });

  it("keeps the originating list query when a new version is saved", async () => {
    renderEditor(`/inventory/sync/mappings/mapping-1/edit?provider=${PROVIDER_ID}&ruleSearch=inv`);
    await screen.findByRole("textbox", { name: /configuration name/i });

    fireEvent.click(screen.getByRole("button", { name: /save as v2/i }));

    await waitFor(() =>
      expect(screen.getByLabelText("Current URL")).toHaveTextContent(
        `/inventory/sync/mappings/mapping-2/edit?provider=${PROVIDER_ID}&ruleSearch=inv`,
      ),
    );
  });

  it("carries the source scope from the scoped create route into the saved version", async () => {
    const created = { ...config, id: "mapping-2", version: 1, name: "Created from source" };
    api.create.mockResolvedValue(created);
    renderEditor(`/inventory/sync/${PROVIDER_ID}/mappings/new`);

    fireEvent.change(screen.getByRole("textbox", { name: /configuration name/i }), {
      target: { value: "Created from source" },
    });
    fireEvent.click(screen.getByRole("button", { name: en.save }));

    await waitFor(() =>
      expect(screen.getByLabelText("Current URL")).toHaveTextContent(
        `/inventory/sync/mappings/mapping-2/edit?provider=${PROVIDER_ID}`,
      ),
    );
  });

  it("links the in-flight banner to the source runs, not to a version job list", async () => {
    api.get.mockResolvedValue({ ...config, provider_id: PROVIDER_ID, in_flight_job_count: 2 });
    renderEditor(`/inventory/sync/mappings/mapping-1/readonly?provider=${PROVIDER_ID}&ruleSearch=inv`);
    await screen.findByText("2 sync jobs are running on v1; in-flight jobs continue.");

    const runs = screen.getByRole("link", { name: "Source runs" });
    expect(runs).toHaveAttribute("href", `/inventory/sync/${PROVIDER_ID}/runs?ruleSearch=inv`);
    expect(runs.getAttribute("href")).not.toContain("/jobs");
  });
});

describe("SyncMappingEditor provider-scoped catalogue", () => {
  it("drops the previous provider's catalogue when the provider changes", async () => {
    api.providers.mockResolvedValue({ items: [
      { id: "provider-a", providerId: "netbox", name: "Provider A", config: {}, enabled: true, secretFields: [] },
      { id: "provider-b", providerId: "custom", name: "Provider B", config: {}, enabled: true, secretFields: [] },
    ], total: 2 });
    api.sourceCatalogue.mockImplementation((providerId: string) => Promise.resolve(
      providerId === "provider-a"
        ? { coverage: "complete", ruleApplied: false,
            resources: [{ entity: "dcim.cables", operations: ["read_page"], unmappedOperations: [], fields: [] }],
            capabilities: [{ entity: "dcim.cables", operations: ["read_page"], fields: [] }] }
        : { coverage: "unknown", ruleApplied: false, resources: [], capabilities: [] }));
    renderEditor("/inventory/sync/mappings/new");

    const providerSelect = screen.getByRole("combobox", { name: /provider/i });
    await waitFor(() => expect(providerSelect).toBeEnabled());
    fireEvent.click(providerSelect);
    fireEvent.click(await screen.findByRole("option", { name: /Provider A/ }));
    fireEvent.click(screen.getAllByRole("button", { name: en.sync.mapping.addEntity })[0]!);
    expect(await screen.findByText("dcim.cables")).toBeInTheDocument();
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: en.cancel }));

    fireEvent.click(providerSelect);
    fireEvent.click(await screen.findByRole("option", { name: /Provider B/ }));
    fireEvent.click(screen.getAllByRole("button", { name: en.sync.mapping.addEntity })[0]!);
    expect(
      await screen.findByText(
        en.sync.mapping.sourceCatalogueEmpty.replace("{{coverage}}", "unknown"),
      ),
    ).toBeInTheDocument();
    expect(screen.queryByText("dcim.cables")).not.toBeInTheDocument();
    await waitFor(() => expect(api.sourceCatalogue).toHaveBeenCalledWith("provider-b", "pull"));
  });
});
