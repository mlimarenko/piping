import { fireEvent, render as rtlRender, screen, waitFor, within } from "@testing-library/react";
import type { ReactElement } from "react";
import { QueryClient, QueryClientProvider, useQuery } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type * as ReactI18next from "react-i18next";
import { InventoryOrderingSetting } from "./InventoryOrderingSetting";
import { useAdminSettingDefaults, useSetting } from "@/shared/settings/hooks";
import { useSettingsSync } from "@/shared/settings/sync";
import { INVENTORY_ORDERING_SETTING } from "@/shared/settings/inventoryOrdering";
import type * as SettingsApi from "@/shared/settings/api";
import { TooltipProvider } from "@/shared/ui-primitives/tooltip";

const render = (ui: ReactElement) => rtlRender(ui, { wrapper: ({ children }) => <TooltipProvider>{children}</TooltipProvider> });

const mocks = vi.hoisted(() => ({ fields: vi.fn(), resources: vi.fn(), rows: vi.fn(), fetchSetting: vi.fn(), put: vi.fn(), remove: vi.fn(), adminPut: vi.fn(), adminRemove: vi.fn() }));
vi.mock("@/features/inventory/list-fields-api", () => ({ listInventoryFields: mocks.fields }));
vi.mock("@/features/inventory/api", () => ({ listAllResources: mocks.resources }));
vi.mock("@/features/inventory/components/inventory/inventoryTypes", () => ({ tabConfig: [{ key: "Sites" }, { key: "Device Roles" }] }));
vi.mock("@/features/inventory/resourceOptions", () => ({ inventoryResourceDisplayName: (resource: { name: string }) => resource.name }));
vi.mock("@/shared/settings/api", async original => ({
  ...(await original<typeof SettingsApi>()),
  fetchEffectiveSetting: mocks.fetchSetting, upsertUserSetting: mocks.put, deleteUserSetting: mocks.remove,
  upsertAdminSettingDefault: mocks.adminPut, deleteAdminSettingDefault: mocks.adminRemove,
}));
vi.mock("react-i18next", async (original) => ({ ...(await original<typeof ReactI18next>()), useTranslation: () => ({ t: (key: string, options?: { defaultValue?: string }) => options?.defaultValue ?? key }) }));

const field = (name: string, extra = {}) => ({ field: name, label_key: `field.${name}`, label: name, value_type: "string", category_entity: null, sortable: true, filterable: true, searchable: true, ...extra });
const response = (context: string) => ({
  context,
  fields: context === "connections"
    ? [field("name"), field("site", { category_entity: "Sites" }), field("hidden", { sortable: false })]
    : [field("name"), field("cf_color", { label: "Color" })],
  ordering: [{ field: "name", direction: "asc" }],
});

describe("ordering metadata refresh", () => {
  let direction: "asc" | "desc";
  const initial = { contexts: { "dcim.site": [{ field: "name", direction: "desc" }] } };
  function OrderingPage({ name }: { name: string }) {
    useSettingsSync();
    const setting = useSetting(INVENTORY_ORDERING_SETTING, initial);
    const admin = useAdminSettingDefaults({ enabled: false });
    const metadata = useQuery({
      queryKey: ["inventory", "list-fields", "dcim.site"],
      queryFn: () => mocks.fields("dcim.site") as Promise<ReturnType<typeof response>>,
    });
    const connections = useQuery({
      queryKey: ["inventory", "list-fields", "connections"],
      queryFn: () => mocks.fields("connections") as Promise<ReturnType<typeof response>>,
    });
    const rows = useQuery({
      queryKey: ["inventory", "resources", "Sites", { ordering: metadata.data?.ordering }],
      queryFn: () => mocks.rows() as Promise<string>,
      enabled: metadata.isSuccess && !metadata.isFetching,
    });
    return <div data-testid={name}>
      <InventoryOrderingSetting value={setting.value} onChange={(next) => { void setting.setValue(next as typeof initial); }} />
      <output data-testid={`${name}-ordering`}>{metadata.data?.ordering[0]?.direction}</output>
      <table><tbody><tr><td>{rows.data}</td></tr></tbody></table>
      <output data-testid={`${name}-connections`}>{connections.data?.ordering[0]?.direction}</output>
      <button onClick={() => { void setting.resetValue(); }}>Reset personal ordering</button>
      <button onClick={() => { void setting.setValue(initial); }}>Save personal ordering</button>
      <button onClick={() => { void admin.upsertDefaultAsync({ key: INVENTORY_ORDERING_SETTING, value: initial }); }}>Save system ordering</button>
      <button onClick={() => { void admin.deleteDefaultAsync(INVENTORY_ORDERING_SETTING); }}>Reset system ordering</button>
    </div>;
  }
  function makeClient(id: string) {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity }, mutations: { retry: false } } });
    client.setQueryData(["auth", "me"], { id });
    client.setQueryData(["settings", "effective", INVENTORY_ORDERING_SETTING], {
      key: INVENTORY_ORDERING_SETTING, value: initial, source: "user", user_value: initial, instance_value: { contexts: {} },
    });
    return client;
  }
  beforeEach(() => {
    vi.clearAllMocks();
    direction = "desc";
    mocks.resources.mockResolvedValue([]);
    mocks.rows.mockImplementation(() => Promise.resolve(direction === "asc" ? "QA site 01" : "QA site 24"));
    mocks.fields.mockImplementation((context: string) => Promise.resolve({
      ...response(context), ordering: [{ field: "name", direction }],
    }));
    mocks.fetchSetting.mockImplementation(() => Promise.resolve({
      key: INVENTORY_ORDERING_SETTING,
      value: direction === "desc" ? initial : { contexts: {} },
      source: direction === "desc" ? "user" : "instance",
      instance_value: { contexts: {} },
    }));
    mocks.remove.mockImplementation(() => { direction = "asc"; return Promise.resolve(); });
    mocks.put.mockImplementation(() => { direction = "desc"; return Promise.resolve(); });
    mocks.adminPut.mockImplementation((key: string, value: unknown) => {
      direction = "asc"; return Promise.resolve({ key, value });
    });
    mocks.adminRemove.mockImplementation(() => { direction = "desc"; return Promise.resolve(); });
  });

  it("refreshes the mounted editor and table metadata after personal reset, locally and in another tab", async () => {
    const first = makeClient("alice");
    const second = makeClient("alice");
    render(<>
      <QueryClientProvider client={first}><OrderingPage name="first" /></QueryClientProvider>
      <QueryClientProvider client={second}><OrderingPage name="second" /></QueryClientProvider>
    </>);
    for (const name of ["first", "second"]) {
      const page = within(screen.getByTestId(name));
      await waitFor(() => expect(page.getByRole("cell")).toHaveTextContent("QA site 24"));
      fireEvent.click(page.getByRole("combobox", { name: "Context" }));
      fireEvent.click(screen.getByRole("option", { name: "Sites" }));
      await waitFor(() => expect(page.getByRole("button", { name: "Direction 1" })).toHaveTextContent("Descending"));
    }
    fireEvent.click(within(screen.getByTestId("first")).getByRole("button", { name: "Reset personal ordering" }));
    for (const name of ["first", "second"]) {
      const page = within(screen.getByTestId(name));
      await waitFor(() => expect(page.getByRole("cell")).toHaveTextContent("QA site 01"));
      await waitFor(() => expect(page.getByRole("button", { name: "Direction 1" })).toHaveTextContent("Ascending"));
      await waitFor(() => expect(screen.getByTestId(`${name}-connections`)).toHaveTextContent("asc"));
    }
    expect(mocks.remove).toHaveBeenCalledWith(INVENTORY_ORDERING_SETTING);
  });

  it("refreshes metadata on user and system writes and system reset, but not on failure", async () => {
    const client = makeClient("alice");
    render(<QueryClientProvider client={client}><OrderingPage name="first" /></QueryClientProvider>);
    const page = within(screen.getByTestId("first"));
    await waitFor(() => expect(page.getByRole("cell")).toHaveTextContent("QA site 24"));
    mocks.remove.mockRejectedValueOnce(new Error("reset failed"));
    const before = mocks.fields.mock.calls.length;
    fireEvent.click(page.getByRole("button", { name: "Reset personal ordering" }));
    await waitFor(() => expect(mocks.remove).toHaveBeenCalled());
    expect(page.getByRole("cell")).toHaveTextContent("QA site 24");
    expect(mocks.fields).toHaveBeenCalledTimes(before);
    fireEvent.click(page.getByRole("button", { name: "Save system ordering" }));
    await waitFor(() => expect(page.getByRole("cell")).toHaveTextContent("QA site 01"));
    fireEvent.click(page.getByRole("button", { name: "Save personal ordering" }));
    await waitFor(() => expect(mocks.put).toHaveBeenCalledWith(INVENTORY_ORDERING_SETTING, initial));
    await waitFor(() => expect(page.getByRole("cell")).toHaveTextContent("QA site 24"));
    fireEvent.click(page.getByRole("button", { name: "Save system ordering" }));
    await waitFor(() => expect(page.getByRole("cell")).toHaveTextContent("QA site 01"));
    fireEvent.click(page.getByRole("button", { name: "Reset system ordering" }));
    await waitFor(() => expect(page.getByRole("cell")).toHaveTextContent("QA site 24"));
  });

  it("refreshes another identity's metadata after a system ordering change", async () => {
    render(<>
      <QueryClientProvider client={makeClient("alice")}><OrderingPage name="first" /></QueryClientProvider>
      <QueryClientProvider client={makeClient("bob")}><OrderingPage name="second" /></QueryClientProvider>
    </>);
    const first = within(screen.getByTestId("first"));
    const second = within(screen.getByTestId("second"));
    await waitFor(() => expect(second.getByRole("cell")).toHaveTextContent("QA site 24"));
    fireEvent.click(first.getByRole("button", { name: "Save system ordering" }));
    await waitFor(() => expect(second.getByRole("cell")).toHaveTextContent("QA site 01"));
    await waitFor(() => expect(screen.getByTestId("second-connections")).toHaveTextContent("asc"));
    fireEvent.click(first.getByRole("button", { name: "Reset system ordering" }));
    await waitFor(() => expect(second.getByRole("cell")).toHaveTextContent("QA site 24"));
  });
});
function setup(value: unknown = { contexts: {} }) {
  const onChange = vi.fn();
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: 0 } } });
  render(<QueryClientProvider client={client}><InventoryOrderingSetting value={value} onChange={onChange} /></QueryClientProvider>);
  return onChange;
}

describe("InventoryOrderingSetting", () => {
  beforeEach(() => {
    mocks.fields.mockReset().mockImplementation((context: string) => Promise.resolve(response(context)));
    mocks.resources.mockReset().mockResolvedValue([]);
  });

  it("loads selected context fields and writes only that context, preserving others", async () => {
    const onChange = setup({ contexts: { connections: [{ field: "name", direction: "desc" }] } });
    await screen.findByRole("button", { name: "Direction 1" });
    fireEvent.click(screen.getByRole("combobox", { name: "Context" }));
    fireEvent.click(screen.getByRole("option", { name: "Sites" }));
    expect(onChange).not.toHaveBeenCalled();
    await waitFor(() => expect(mocks.fields).toHaveBeenCalledWith("dcim.site"));
    const add = await screen.findByRole("combobox", { name: "Add ordering key" });
    await waitFor(() => expect(add).toBeEnabled());
    fireEvent.click(add);
    fireEvent.click(screen.getByRole("option", { name: "Color" }));
    expect(onChange).toHaveBeenCalledWith({ contexts: {
      connections: [{ field: "name", direction: "desc" }],
      "dcim.site": [{ field: "name", direction: "asc" }, { field: "cf_color", direction: "asc" }],
    } });
    expect(mocks.resources).not.toHaveBeenCalled();
  });

  it("keeps an explicit empty override rather than using the server default", async () => {
    setup({ contexts: { connections: [] } });
    await screen.findByRole("combobox", { name: "Add ordering key" });
    await waitFor(() => expect(screen.getByRole("combobox", { name: "Add ordering key" })).toBeEnabled());
    expect(screen.queryByRole("combobox", { name: "Field 1" })).not.toBeInTheDocument();
  });

  it("clears old options and blocks editing while new metadata is pending", async () => {
    mocks.fields.mockImplementation((context: string) => context === "connections" ? Promise.resolve(response(context)) : new Promise(() => {}));
    setup();
    await screen.findByRole("button", { name: "Direction 1" });
    fireEvent.click(screen.getByRole("combobox", { name: "Context" }));
    fireEvent.click(screen.getByRole("option", { name: "Sites" }));
    expect(screen.queryByRole("combobox", { name: "Field 1" })).not.toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: "Add ordering key" })).toBeDisabled();
    expect(screen.getByRole("status")).toHaveTextContent("Loading");
  });

  it("blocks editing after a metadata error", async () => {
    mocks.fields.mockRejectedValue(new Error("unavailable"));
    setup();
    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent("unknownError"));
    expect(screen.getByRole("combobox", { name: "Add ordering key" })).toBeDisabled();
  });

  it("fetches only selected category entity and persists its UUID", async () => {
    const id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
    mocks.resources.mockResolvedValue([{ id, name: "London" }]);
    const onChange = setup({ contexts: { connections: [{ field: "site", direction: "asc" }] } });
    const select = await screen.findByRole("combobox", { name: "Add category site" });
    await waitFor(() => expect(select).toBeEnabled());
    expect(mocks.resources).toHaveBeenCalledTimes(1);
    expect(mocks.resources).toHaveBeenCalledWith("Sites");
    fireEvent.click(select);
    fireEvent.click(screen.getByRole("option", { name: "London" }));
    expect(onChange).toHaveBeenCalledWith({ contexts: { connections: [{ field: "site", direction: "asc", category_value_ids: [id] }] } });
  });
});
