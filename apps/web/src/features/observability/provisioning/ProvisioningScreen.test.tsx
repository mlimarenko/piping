import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";
import { render } from "@/test/pageChrome";
import { AllPermissions } from "@/test/permissions";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import "@/shared/i18n";
import ProvisioningScreen from "./ProvisioningScreen";
import type * as ProvisioningApi from "./api";
import type * as ObservabilityApi from "../api";
import type * as InventoryApi from "@/features/inventory/api";
import type * as SecretsApi from "@/features/automation-secrets/api";

const api = vi.hoisted(() => ({
  listSources: vi.fn(),
  getCatalog: vi.fn(),
  refreshCatalog: vi.fn(),
  listPolicies: vi.fn(), savePolicy: vi.fn(), deletePolicy: vi.fn(), getWriterCredential: vi.fn(), setWriterCredential: vi.fn(),
  getPreview: vi.fn(), activatePolicy: vi.fn(), adoptHost: vi.fn(), getSummary: vi.fn(),
  listBindings: vi.fn(), listJournal: vi.fn(), bindingAction: vi.fn(), listSecrets: vi.fn(),
  listInventory: vi.fn(),
}));
vi.mock("./api", async (original) => ({ ...(await original<typeof ProvisioningApi>()), ...api }));
vi.mock("@/features/observability/api", async (original) => ({
  ...(await original<typeof ObservabilityApi>()),
  listQuerySources: async () => {
    const items = await api.listSources();
    return { items, total: items.length };
  },
}));
vi.mock("@/features/inventory/api", async (original) => ({
  ...(await original<typeof InventoryApi>()),
  listAllResources: api.listInventory,
}));
vi.mock("@/features/automation-secrets/api", async (original) => ({
  ...(await original<typeof SecretsApi>()),
  listAutomationSecrets: api.listSecrets,
}));

function mount(readOnly = false) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  const content = <ProvisioningScreen />;
  return render(<QueryClientProvider client={client}>{
    readOnly
      ? <PermissionsContext.Provider value={{
          roles: [], isAdmin: false, can: (action) => action === "READ", canAny: () => false, hasRole: () => false, userId: null, scopeKey: "test:read-only",
        }}>{content}</PermissionsContext.Provider>
      : <AllPermissions>{content}</AllPermissions>
  }</QueryClientProvider>);
}

beforeEach(() => {
  Object.values(api).forEach((mock) => mock.mockReset());
  api.listSources.mockResolvedValue([]);
  api.listPolicies.mockResolvedValue([]);
  api.getSummary.mockResolvedValue({ total: 0, active: 0, pending: 0, paused: 0, conflict: 0, uncertain: 0, error: 0, missing: 0, retired: 0, due_work: 0 });
  api.listBindings.mockResolvedValue([]);
  api.listJournal.mockResolvedValue([]);
  api.listSecrets.mockResolvedValue([]);
  api.getWriterCredential.mockResolvedValue({ query_source_id: "source", writer_bound: false });
  api.listInventory.mockImplementation((entity) => Promise.resolve(
    entity === "Devices" ? [{ id: objectId, name: "router" }]
      : entity === "Virtual Machines" ? [{ id: "22222222-2222-4222-8222-222222222222", name: "vm-lab" }]
        : entity === "Device Roles" ? [{ id: "33333333-3333-4333-8333-333333333333", name: "Server" }]
          : [],
  ));
});

async function selectSource() {
  fireEvent.keyDown(await screen.findByRole("combobox", { name: "Zabbix source" }), { key: "ArrowDown" });
  fireEvent.click(await screen.findByRole("option", { name: "Zabbix (zabbix)" }));
}

async function selectObject() {
  const picker = await screen.findByRole("combobox", { name: "Object" });
  await waitFor(() => expect(picker).toBeEnabled());
  fireEvent.click(picker);
  fireEvent.click(await screen.findByRole("option", { name: "router" }));
}

it("explains when no Zabbix source exists", async () => {
  mount();
  expect(await screen.findByText("No Zabbix query sources")).toBeInTheDocument();
});

it("blocks activation for an unsupported catalog version", async () => {
  api.listSources.mockResolvedValue([{ id: "source", name: "Zabbix", slug: "zabbix", source_type: "zabbix", enabled: true }]);
  api.getCatalog.mockResolvedValue({ query_source_id: "source", api_version: "6.4.0", fetched_at: null, groups: [], templates: [], proxies: [], proxy_groups: [] });
  api.listPolicies.mockResolvedValue([policy]);
  api.getPreview.mockResolvedValue({ ...basePreview, activation_blockers: ["Zabbix 7 required"] });
  mount();
  await selectSource();
  expect(await screen.findByText("Zabbix 7 or later is required. Activation is blocked.")).toBeInTheDocument();
  fireEvent.click(await screen.findByRole("radio", { name: /Default/ }));
  await selectObject();
  fireEvent.click(screen.getByRole("button", { name: "Run preview" }));
  await screen.findByText(/Matched revision: 3/);
  expect(screen.getByRole("button", { name: "Activate" })).toBeDisabled();
});

const objectId = "11111111-1111-4111-8111-111111111111";
const source = { id: "source", name: "Zabbix", slug: "zabbix", source_type: "zabbix", enabled: true };
const catalog = { query_source_id: "source", api_version: "7.0.0", fetched_at: null, groups: [], templates: [], proxies: [], proxy_groups: [] };
const policy = { id: "policy", query_source_id: "source", scope_type: "global", scope_id: null, name: "Default", enabled: true, writer_enabled: false, spec: {}, revision: 3 };
const basePreview = { source_id: "source", object_kind: "device", object_id: objectId, object_name: "router", has_policy: true, writer_enabled: false, policy_revision: 3, matched_policy_ids: ["policy"], desired: { name: "router" }, current_hostid: null, current_name: null, owned_by_piping: false, can_activate: true, activation_blockers: [], conflicts: [], warnings: [], changes: [] };

async function chooseSource(readOnly = false) {
  api.listSources.mockResolvedValue([source]);
  api.getCatalog.mockResolvedValue(catalog);
  mount(readOnly);
  await selectSource();
  await screen.findByText("Policies");
}

it("creates a policy with a typed sparse spec", async () => {
  api.savePolicy.mockResolvedValue(policy);
  await chooseSource();
  fireEvent.click(screen.getByRole("button", { name: "New policy" }));
  fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Linux" } });
  fireEvent.click(screen.getByRole("button", { name: "Add interface" }));
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(api.savePolicy).toHaveBeenCalledWith(expect.objectContaining({
    name: "Linux", scope_type: "global", scope_id: null,
    spec: expect.objectContaining({ interfaces: [{ role: "agent", use_ip: true, port: 10050 }] }),
  }), undefined));
});

it("renders preview conflicts and blocks activation when the preview has blockers", async () => {
  api.listPolicies.mockResolvedValue([policy]);
  api.getPreview.mockResolvedValue({ ...basePreview, conflicts: ["Foreign ownership marker"], activation_blockers: ["Resolve conflict"] });
  await chooseSource();
  fireEvent.click(await screen.findByRole("radio", { name: /Default/ }));
  await selectObject();
  fireEvent.click(screen.getByRole("button", { name: "Run preview" }));
  expect(await screen.findByText("Foreign ownership marker")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Activate" })).toBeDisabled();
});

it("does not activate when the server rejects the plan even without explicit blockers", async () => {
  api.listPolicies.mockResolvedValue([policy]);
  api.getPreview.mockResolvedValue({ ...basePreview, conflicts: ["Foreign ownership marker"], can_activate: false });
  await chooseSource();
  fireEvent.click(await screen.findByRole("radio", { name: /Default/ }));
  await selectObject();
  fireEvent.click(screen.getByRole("button", { name: "Run preview" }));
  await screen.findByText("Foreign ownership marker");
  expect(screen.getByRole("button", { name: "Activate" })).toBeDisabled();
});

it("does not activate a preview for another object", async () => {
  api.listPolicies.mockResolvedValue([policy]);
  api.getPreview.mockResolvedValue({ ...basePreview, object_id: "different" });
  await chooseSource();
  fireEvent.click(await screen.findByRole("radio", { name: /Default/ }));
  await selectObject();
  fireEvent.click(screen.getByRole("button", { name: "Run preview" }));
  await screen.findByText(/Matched revision: 3/);
  expect(screen.getByRole("button", { name: "Activate" })).toBeDisabled();
});

it("requires a matched policy and confirmation, and sends its own revision", async () => {
  api.listPolicies.mockResolvedValue([policy]);
  api.getPreview.mockResolvedValueOnce({ ...basePreview, matched_policy_ids: [] }).mockResolvedValueOnce({ ...basePreview, policy_revision: 8 });
  api.activatePolicy.mockResolvedValue(policy);
  await chooseSource();
  fireEvent.click(await screen.findByRole("radio", { name: /Default/ }));
  await selectObject();
  fireEvent.click(screen.getByRole("button", { name: "Run preview" }));
  await screen.findByText(/Matched revision: 3/);
  expect(screen.getByRole("button", { name: "Activate" })).toBeDisabled();
  fireEvent.click(screen.getByRole("button", { name: "Run preview" }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Activate" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Activate" }));
  expect(api.activatePolicy).not.toHaveBeenCalled();
  fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Confirm" }));
  await waitFor(() => expect(api.activatePolicy).toHaveBeenCalledWith("policy", 3));
});

it("activates a matched tenant policy even when the aggregate revision differs", async () => {
  api.listPolicies.mockResolvedValue([{ ...policy, scope_type: "tenant", scope_id: objectId }]);
  api.getPreview.mockResolvedValue({ ...basePreview, policy_revision: 9 });
  api.activatePolicy.mockResolvedValue(policy);
  await chooseSource();
  fireEvent.click(await screen.findByRole("radio", { name: /Default/ }));
  await selectObject();
  fireEvent.click(screen.getByRole("button", { name: "Run preview" }));
  await screen.findByText(/Matched revision: 9/);
  expect(screen.getByRole("button", { name: "Activate" })).toBeEnabled();
  fireEvent.click(screen.getByRole("button", { name: "Activate" }));
  fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Confirm" }));
  await waitFor(() => expect(api.activatePolicy).toHaveBeenCalledWith("policy", 3));
});

it("loads the selected source writer status", async () => {
  api.getWriterCredential.mockResolvedValue({ query_source_id: "source", writer_bound: true });
  await chooseSource();
  expect(await screen.findByText("Writer bound")).toBeInTheDocument();
  expect(api.getWriterCredential).toHaveBeenCalledWith("source");
});

it("shows an unbound writer status", async () => {
  await chooseSource();
  expect(await screen.findByText("Writer not bound")).toBeInTheDocument();
});
it("requires explicit adoption confirmation", async () => {
  api.adoptHost.mockResolvedValue({});
  await chooseSource();
  await selectObject();
  fireEvent.change(screen.getByLabelText("Zabbix host ID"), { target: { value: "123" } });
  fireEvent.click(screen.getByRole("button", { name: "Adopt host" }));
  expect(api.adoptHost).not.toHaveBeenCalled();
  fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Confirm" }));
  await waitFor(() => expect(api.adoptHost).toHaveBeenCalledWith("source", "device", objectId, "123"));
});

it("shows safe status and journal errors without raw backend messages", async () => {
  api.getSummary.mockRejectedValue(new Error("secret summary error"));
  api.listBindings.mockResolvedValue([{ id: "binding", object_name: "router", state: "error", zabbix_hostid: "123", revision: 3, last_synced_at: null, last_error: "secret binding error" }]);
  api.listJournal.mockRejectedValue(new Error("secret journal error"));
  await chooseSource();
  fireEvent.click(await screen.findByRole("button", { name: "Journal" }));
  await waitFor(() => expect(screen.getAllByText("Operation failed.").length).toBeGreaterThanOrEqual(2));
  expect(screen.queryByText(/secret .* error/)).not.toBeInTheDocument();
});

it("does not display raw errors from the catalog", async () => {
  api.listSources.mockResolvedValue([{ id: "source", name: "Zabbix", slug: "zabbix", source_type: "zabbix", enabled: true }]);
  api.getCatalog.mockRejectedValue(new Error("private backend details"));
  mount();
  await selectSource();
  expect(await screen.findByText("Could not load provisioning data.")).toBeInTheDocument();
  expect(screen.queryByText("private backend details")).not.toBeInTheDocument();
});

it("binds a named writer secret without offering a raw UUID input", async () => {
  const secretId = "44444444-4444-4444-8444-444444444444";
  api.listSecrets.mockResolvedValue([{
    id: secretId, key: "Zabbix writer", description: null, has_value: true, is_masked: true,
    usage_count: 0, created_at: "2026-01-01T00:00:00Z",
  }]);
  api.setWriterCredential.mockResolvedValue({ query_source_id: "source", writer_bound: true });
  await chooseSource();
  const picker = screen.getByRole("combobox", { name: "Named write secret" });
  await waitFor(() => expect(picker).toBeEnabled());
  fireEvent.keyDown(picker, { key: "ArrowDown" });
  fireEvent.click(await screen.findByRole("option", { name: "Zabbix writer" }));
  fireEvent.click(screen.getByRole("button", { name: "Bind" }));
  await waitFor(() => expect(api.setWriterCredential).toHaveBeenCalledWith("source", secretId));
  expect(screen.queryByRole("textbox", { name: /UUID/i })).not.toBeInTheDocument();
});

it("keeps broader settings inherited when a role policy only changes its name", async () => {
  api.savePolicy.mockResolvedValue(policy);
  await chooseSource();
  fireEvent.click(screen.getByRole("button", { name: "New policy" }));
  fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Servers" } });
  fireEvent.keyDown(screen.getByRole("combobox", { name: "Scope" }), { key: "ArrowDown" });
  fireEvent.click(await screen.findByRole("option", { name: "Role" }));
  fireEvent.click(screen.getByRole("combobox", { name: /Target/ }));
  fireEvent.click(await screen.findByRole("option", { name: "Server" }));
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(api.savePolicy).toHaveBeenCalled());
  const saved = api.savePolicy.mock.calls[0]?.[0];
  expect(saved).toMatchObject({ scope_type: "role", scope_id: "33333333-3333-4333-8333-333333333333" });
  expect(saved.spec.host_enabled).toBeUndefined();
  expect(saved.spec.template_removal).toBeUndefined();
  expect(saved.spec.interfaces).toBeUndefined();
  expect(saved.spec.inventory).toBeUndefined();
});

it("does not expose write actions to a read-only operator", async () => {
  api.listPolicies.mockResolvedValue([policy]);
  await chooseSource(true);
  expect(screen.queryByRole("button", { name: "New policy" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Refresh catalog" })).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Bind" })).toBeDisabled();
  expect(screen.getByRole("combobox", { name: "Named write secret" })).toBeDisabled();
  fireEvent.click(screen.getByRole("button", { name: "Bind" }));
  expect(api.setWriterCredential).not.toHaveBeenCalled();
});

it("disables secret selection on lookup failure without exposing the backend error", async () => {
  api.listSecrets.mockRejectedValue(new Error("private secret lookup failure"));
  await chooseSource();
  expect(await screen.findByText("Could not load named secrets.")).toBeInTheDocument();
  expect(screen.getByRole("combobox", { name: "Named write secret" })).toBeDisabled();
  expect(screen.queryByRole("textbox", { name: /UUID/i })).not.toBeInTheDocument();
  expect(screen.queryByText("private secret lookup failure")).not.toBeInTheDocument();
});
