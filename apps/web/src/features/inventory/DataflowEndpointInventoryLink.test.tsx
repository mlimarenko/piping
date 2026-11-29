import { act, render, screen, waitFor, within } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { ApiError } from "@/shared/api/client";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import DataflowEndpointPreview from "./DataflowEndpointPreview";
import type * as InventoryApi from "./api";
import type { DataflowEndpointResponse, DataflowEndpointResolution } from "./dataflows-api";

const get = vi.hoisted(() => vi.fn());
vi.mock("./api", async original => ({ ...(await original<typeof InventoryApi>()), getResourceWithRaw: get }));
const resolveEndpoint = vi.hoisted(() => vi.fn());
vi.mock("./dataflows-api", async original => ({ ...(await original()), resolveDataflowEndpoint: resolveEndpoint }));

const DATAFLOW_URL = "/inventory/dataflows?view=topology&focus=db";
const RETURN = encodeURIComponent(DATAFLOW_URL);
const permissions = (scopeKey: string, canRead = true): PermissionsValue => ({
  roles: [], isAdmin: false, userId: scopeKey, scopeKey,
  can: (action, resource) => canRead && action === "READ" && resource === "INVENTORY",
  canAny: () => false, hasRole: () => false,
});

function endpoint(object_type: DataflowEndpointResponse["object_type"], object_id: string, label: string): DataflowEndpointResponse {
  return { object_type, object_id, label, address_mode: "default", ipaddresses: [] };
}

const resolution = (value: DataflowEndpointResponse): DataflowEndpointResolution => ({
  endpoint: value, members: [], addresses: [], ipaddresses: [], default_ipaddresses: [], diagnostics: [],
});

const row = (id: string, name: string) => ({ resource: { id, name, type: "device" }, raw: {} } as unknown as Awaited<ReturnType<typeof InventoryApi.getResourceWithRaw>>);

const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });

function preview(value: DataflowEndpointResponse, scope: PermissionsValue, open = true) {
  return <QueryClientProvider client={client}>
    <PermissionsContext.Provider value={scope}>
      <MemoryRouter initialEntries={[DATAFLOW_URL]}><DataflowEndpointPreview endpoint={value} open={open} onClose={vi.fn()} onCloseAutoFocus={vi.fn()} /></MemoryRouter>
    </PermissionsContext.Provider>
  </QueryClientProvider>;
}

describe("inventory detail link from a resolved graph endpoint", () => {
  beforeEach(() => { vi.clearAllMocks(); get.mockReset(); resolveEndpoint.mockReset(); client.clear(); });

  it("opens the canonical persisted card with the existing Dataflow URL as return context", async () => {
    const value = endpoint("dcim.device", "dev-1", "db-primary-01");
    resolveEndpoint.mockResolvedValue(resolution(value));
    get.mockResolvedValue(row("dev-1", "db-primary-01"));
    render(preview(value, permissions("scope-a")));

    const link = await screen.findByRole("link", { name: "Open the inventory record for db-primary-01" });
    expect(link).toHaveAttribute("href", `/inventory/resources/Devices/dev-1?return=${RETURN}`);
    expect(screen.getByRole("link", { name: "Open the inventory record for db-primary-01" })).toHaveTextContent("Open inventory record");
  });

  it.each([
    ["dcim.device", "Devices", "device-1"],
    ["virtualization.virtualmachine", "Virtual%20Machines", "vm-1"],
    ["ipam.service", "Services", "service-1"],
    ["ipam.ipaddress", "IP%20Addresses", "ip-1"],
  ] as const)("maps %s to the %s persisted detail route", async (object_type, entity, id) => {
    const value = endpoint(object_type, id, "Concrete object");
    resolveEndpoint.mockResolvedValue(resolution(value));
    get.mockResolvedValue(row(id, "Concrete object"));
    render(preview(value, permissions("scope-a")));
    const link = await screen.findByRole("link", { name: "Open the inventory record for Concrete object" });
    expect(link).toHaveAttribute("href", `/inventory/resources/${entity}/${id}?return=${RETURN}`);
  });

  it("keeps an aggregate selector aggregate without a link to a member", async () => {
    const value = endpoint("inventory.addressgroup", "group-1", "Web fleet");
    resolveEndpoint.mockResolvedValue({
      ...resolution(value),
      members: [{ host: { object_type: "dcim.device", object_id: "dev-1", label: "web-prod-01" }, addresses: [{ cidr: "192.0.2.11/32", vrf_id: null }], diagnostics: [] }],
    });
    render(preview(value, permissions("scope-a")));
    const dialog = await screen.findByRole("dialog", { name: "Web fleet" });
    expect(await within(dialog).findByText("This selector is an aggregate; it does not link to a single member's inventory card. Resolved membership is shown below.")).toBeInTheDocument();
    expect(within(dialog).queryByRole("link", { name: /Open the inventory record/ })).not.toBeInTheDocument();
    expect(await within(dialog).findByText("web-prod-01")).toBeInTheDocument();
    expect(get).not.toHaveBeenCalled();
  });

  it("rechecks an aggregate on reopen and hides retained membership when the fresh read is denied", async () => {
    const value = endpoint("inventory.addressgroup", "group-1", "Web fleet");
    const granted: DataflowEndpointResolution = {
      ...resolution(value),
      members: [{ host: { object_type: "dcim.device", object_id: "dev-1", label: "web-prod-01" }, addresses: [{ cidr: "192.0.2.11/32", vrf_id: null }], diagnostics: [] }],
      addresses: [{ cidr: "192.0.2.11/32", vrf_id: null }],
    };
    const denied: { reject: (error: Error) => void } = { reject: () => {} };
    resolveEndpoint.mockResolvedValueOnce(granted).mockImplementationOnce(() => new Promise((_, reject) => { denied.reject = reject; }));
    const tree = (open: boolean) => preview(value, permissions("scope-a"), open);
    const { rerender } = render(tree(true));
    expect(await screen.findByText("web-prod-01")).toBeInTheDocument();
    expect(screen.getAllByText("192.0.2.11/32 · Default VRF").length).toBeGreaterThan(0);

    rerender(tree(false));
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    rerender(tree(true));
    // A retained aggregate must not survive the reopen before its current check answers.
    expect(screen.queryByText("web-prod-01")).not.toBeInTheDocument();
    expect(screen.queryAllByText("192.0.2.11/32 · Default VRF")).toHaveLength(0);
    expect(screen.queryByText("Applied address mode")).not.toBeInTheDocument();
    expect(screen.queryByRole("link", { name: /Open the inventory record/ })).not.toBeInTheDocument();
    expect(await screen.findByText("Resolving inventory members and addresses…")).toBeInTheDocument();

    denied.reject(new ApiError({ status: 404, message: "denied" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Could not resolve this endpoint");
    expect(screen.queryByText("web-prod-01")).not.toBeInTheDocument();
    expect(screen.queryAllByText("192.0.2.11/32 · Default VRF")).toHaveLength(0);
    expect(resolveEndpoint).toHaveBeenCalledTimes(2);
  });

  it("refuses an answer whose resource id is not the requested row", async () => {
    const value = endpoint("dcim.device", "dev-1", "db-primary-01");
    resolveEndpoint.mockResolvedValue(resolution(value));
    get.mockResolvedValue(row("another-device", "Someone else"));
    render(preview(value, permissions("scope-a")));
    const dialog = await screen.findByRole("dialog", { name: "Inventory endpoint" });
    expect(await within(dialog).findByText("This inventory record is not available to the current session.")).toBeInTheDocument();
    expect(within(dialog).queryByRole("link", { name: /Open the inventory record/ })).not.toBeInTheDocument();
    expect(within(dialog).queryByText("Someone else")).not.toBeInTheDocument();
    expect(within(dialog).queryByText("db-primary-01")).not.toBeInTheDocument();
  });

  it.each([404, 403])("shows no name, member or link when the detail read answers %i", async status => {
    const value = endpoint("dcim.device", "dev-1", "db-primary-01");
    resolveEndpoint.mockResolvedValue({
      ...resolution(value),
      members: [{ host: { object_type: "dcim.device", object_id: "dev-1", label: "db-primary-01" }, addresses: [{ cidr: "192.0.2.21/32", vrf_id: null }], diagnostics: [] }],
    });
    get.mockRejectedValue(new ApiError({ status, message: "private diagnostic" }));
    render(preview(value, permissions("scope-a")));
    const dialog = await screen.findByRole("dialog", { name: "Inventory endpoint" });
    expect(await within(dialog).findByText("This inventory record is not available to the current session.")).toBeInTheDocument();
    expect(within(dialog).queryByRole("link", { name: /Open the inventory record/ })).not.toBeInTheDocument();
    expect(within(dialog).queryByText("db-primary-01")).not.toBeInTheDocument();
    expect(within(dialog).queryByText("192.0.2.21/32 · Default VRF")).not.toBeInTheDocument();
    expect(within(dialog).queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
    expect(within(dialog).queryByText("private diagnostic")).not.toBeInTheDocument();
  });

  it("does not reuse a retained success while a current check is pending or denied", async () => {
    const value = endpoint("dcim.device", "dev-1", "db-primary-01");
    resolveEndpoint.mockResolvedValue(resolution(value));
    const deferred: { reject: (error: Error) => void } = { reject: () => {} };
    get.mockResolvedValueOnce(row("dev-1", "db-primary-01"));
    get.mockImplementationOnce(() => new Promise((_, reject) => { deferred.reject = reject; }));
    render(preview(value, permissions("scope-a")));
    expect(await screen.findByRole("link", { name: "Open the inventory record for db-primary-01" })).toBeInTheDocument();

    act(() => { void client.invalidateQueries(); });
    await waitFor(() => expect(screen.queryByRole("link", { name: /Open the inventory record/ })).not.toBeInTheDocument());
    expect(screen.queryByText("db-primary-01")).not.toBeInTheDocument();
    expect(await screen.findByText("Checking the inventory record…")).toBeInTheDocument();

    deferred.reject(new ApiError({ status: 404, message: "gone" }));
    expect(await screen.findByText("This inventory record is not available to the current session.")).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: /Open the inventory record/ })).not.toBeInTheDocument();
    expect(screen.queryByText("db-primary-01")).not.toBeInTheDocument();
  });

  it("reconfirms on a new authorization scope instead of reusing the previous link", async () => {
    const value = endpoint("dcim.device", "dev-1", "db-primary-01");
    resolveEndpoint.mockResolvedValue(resolution(value));
    const pending: { reject: (error: Error) => void } = { reject: () => {} };
    get.mockResolvedValueOnce(row("dev-1", "db-primary-01"));
    get.mockImplementationOnce(() => new Promise((_, reject) => { pending.reject = reject; }));
    const tree = (scope: PermissionsValue) => preview(value, scope);
    const { rerender } = render(tree(permissions("scope-a")));
    expect(await screen.findByRole("link", { name: "Open the inventory record for db-primary-01" })).toBeInTheDocument();

    rerender(tree(permissions("scope-b")));
    expect(screen.queryByRole("link", { name: /Open the inventory record/ })).not.toBeInTheDocument();
    expect(await screen.findByText("Checking the inventory record…")).toBeInTheDocument();
    pending.reject(new ApiError({ status: 404, message: "hidden" }));
    expect(await screen.findByText("This inventory record is not available to the current session.")).toBeInTheDocument();
    expect(get).toHaveBeenCalledTimes(2);
  });

  it("does not reuse a confirmed link after the preview is reopened against a deletion", async () => {
    const value = endpoint("dcim.device", "dev-1", "db-primary-01");
    resolveEndpoint.mockResolvedValue(resolution(value));
    get.mockResolvedValueOnce(row("dev-1", "db-primary-01"));
    get.mockRejectedValueOnce(new ApiError({ status: 404, message: "gone" }));
    const tree = (open: boolean) => preview(value, permissions("scope-a"), open);
    const { rerender } = render(tree(true));
    expect(await screen.findByRole("link", { name: "Open the inventory record for db-primary-01" })).toBeInTheDocument();

    rerender(tree(false));
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    rerender(tree(true));
    const dialog = await screen.findByRole("dialog", { name: "Inventory endpoint" });
    expect(within(dialog).queryByRole("link", { name: /Open the inventory record/ })).not.toBeInTheDocument();
    expect(await within(dialog).findByText("This inventory record is not available to the current session.")).toBeInTheDocument();
    expect(get).toHaveBeenCalledTimes(2);
  });
});
