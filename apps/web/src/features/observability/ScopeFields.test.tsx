import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import type { Resource } from "@/shared/api/types";
import type * as InventoryApi from "@/features/inventory/api";
import ScopeFields from "./ScopeFields";

const search = vi.hoisted(() => vi.fn());
const inventory = vi.hoisted(() => ({ listResourcesForTable: vi.fn() }));
const relations = vi.hoisted(() => ({ selected: new Map<string, Resource>() }));
vi.mock("@/features/connections/api", () => ({ searchConnectionTargets: search }));
vi.mock("@/features/inventory/api", async (original) => ({
  ...(await original<typeof InventoryApi>()),
  listResourcesForTable: inventory.listResourcesForTable,
}));
vi.mock("@/features/inventory/relationLabels", () => ({
  inventoryRelationKey: (entity: string, id: string) => `${entity}:${id}`,
  useInventoryRelations: () => relations.selected,
}));

const ipAddress = (id: string, vrf: string): Resource => ({
  id,
  name: "192.0.2.10/24",
  type: "ip_address",
  dnsName: "db.example",
  primaryIp: "192.0.2.10/24",
  site: "ams",
  vrf,
  vrfName: vrf,
});

beforeEach(async () => {
  vi.resetAllMocks();
  await i18n.changeLanguage("en");
  search.mockResolvedValue([{ id: "search-target", name: "Synthetic search match" }]);
  inventory.listResourcesForTable.mockResolvedValue({
    items: [ipAddress("ip-blue", "vrf-blue"), ipAddress("ip-red", "vrf-red")],
    total: 2,
    limit: 50,
    offset: 0,
  });
  relations.selected = new Map();
});
function mount(allowed = true, scopeType: "connection_target" | "ip_address" = "connection_target", onScopeIdChange = vi.fn(), scopeId = "selected") {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(<QueryClientProvider client={client}><PermissionsContext.Provider value={{ roles: [], isAdmin: false, can: () => allowed, canAny: () => allowed, hasRole: () => false, userId: null, scopeKey: `test:scope-fields:${allowed}` }}><ScopeFields scopeType={scopeType} scopeId={scopeId} onScopeTypeChange={vi.fn()} onScopeIdChange={onScopeIdChange} entities={{ optionsByScope: { role: [], site: [], tenant: [], ip_address: [], connection_target: [{ id: "inventory-target", name: "Not a picker search result" }] }, resolveName: () => allowed ? "Synthetic selected identity" : "Name unavailable", isPending: false }} /></PermissionsContext.Provider></QueryClientProvider>);
}
it("retains bounded lazy target search and uses the common selected identity instead of full inventory options", async () => {
  mount();
  const picker = screen.getByRole("combobox", { name: /^target/i });
  expect(picker).toHaveTextContent("Synthetic selected identity");
  expect(search).not.toHaveBeenCalled();
  fireEvent.click(picker);
  await screen.findByText("Synthetic search match");
  expect(screen.queryByText("Not a picker search result")).not.toBeInTheDocument();
  expect(search).toHaveBeenCalledWith("", 50);
  fireEvent.change(screen.getByPlaceholderText("Search connection targets…"), { target: { value: "edge" } });
  await waitFor(() => expect(search).toHaveBeenCalledWith("edge", 50));
});
it("loads one bounded IP page only when its picker opens and binds the inventory id", async () => {
  const onScopeIdChange = vi.fn();
  mount(true, "ip_address", onScopeIdChange);
  expect(screen.getByRole("combobox", { name: /^scope/i })).toHaveTextContent("IP address");
  // The target is a selection, never a free-text UUID field.
  expect(screen.queryByRole("textbox", { name: /^target/i })).not.toBeInTheDocument();
  expect(inventory.listResourcesForTable).not.toHaveBeenCalled();

  fireEvent.click(screen.getByRole("combobox", { name: /^target/i }));
  fireEvent.click(await screen.findByRole("option", { name: /vrf-blue/i }));
  expect(inventory.listResourcesForTable).toHaveBeenCalledWith("IP Addresses", {
    limit: 50,
    offset: 0,
    search: undefined,
  });
  expect(onScopeIdChange).toHaveBeenCalledWith("ip-blue");

  fireEvent.click(screen.getByRole("combobox", { name: /^target/i }));
  fireEvent.change(screen.getByPlaceholderText("Search IP addresses…"), { target: { value: "192.0.2" } });
  await waitFor(() =>
    expect(inventory.listResourcesForTable).toHaveBeenLastCalledWith(
      "IP Addresses",
      expect.objectContaining({ limit: 50, offset: 0, search: "192.0.2" }),
    ),
  );
});

it("distinguishes equal IP addresses by readable VRF in results and selection", async () => {
  const onScopeIdChange = vi.fn();
  mount(true, "ip_address", onScopeIdChange);
  const target = screen.getByRole("combobox", { name: /^target/i });
  fireEvent.click(target);

  const blue = await screen.findByRole("option", { name: /vrf-blue/i });
  const red = screen.getByRole("option", { name: /vrf-red/i });
  for (const option of [blue, red]) {
    expect(within(option).getByText("192.0.2.10/24")).toBeVisible();
    expect(within(option).getByText(/db\.example/)).toBeVisible();
  }
  expect(within(blue).getByText(/vrf-blue/)).toBeVisible();
  expect(within(red).getByText(/vrf-red/)).toBeVisible();

  fireEvent.click(red);
  expect(onScopeIdChange).toHaveBeenCalledWith("ip-red");
});

it("resolves the selected IP label with its VRF from the canonical reference cache without listing", () => {
  relations.selected.set("IP Addresses:ip-red", ipAddress("ip-red", "vrf-red"));
  mount(true, "ip_address", vi.fn(), "ip-red");
  const target = screen.getByRole("combobox", { name: /^target/i });
  expect(target).toHaveTextContent("192.0.2.10/24");
  expect(target).toHaveTextContent("vrf-red");
  expect(inventory.listResourcesForTable).not.toHaveBeenCalled();
});

it("shows a truthful error instead of empty search results on lookup failure", async () => {
  search.mockRejectedValue(new Error("private synthetic failure"));
  mount();
  fireEvent.click(screen.getByRole("combobox", { name: /^target/i }));
  await screen.findByText("Failed to load");
  expect(screen.queryByText("private synthetic failure")).not.toBeInTheDocument();
});
it("does not request denied target names or leave the picker loading forever", async () => {
  mount(false);
  const picker = screen.getByRole("combobox", { name: /^target/i });
  expect(picker).toHaveTextContent(/^Name unavailable$/);
  fireEvent.click(picker);
  await screen.findByRole("listbox");
  expect(search).not.toHaveBeenCalled();
});
