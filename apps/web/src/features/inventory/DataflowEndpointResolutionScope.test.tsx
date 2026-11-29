import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type * as InventoryApi from "./api";
import "@/shared/i18n";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import DataflowEndpointMembers from "./DataflowEndpointMembers";
import DataflowEndpointPreview from "./DataflowEndpointPreview";
import type { DataflowEndpointResponse, DataflowEndpointResolution } from "./dataflows-api";


const getRow = vi.hoisted(() => vi.fn());
vi.mock("./api", async original => ({ ...(await original<typeof InventoryApi>()), getResourceWithRaw: getRow }));
const ROW_NAMES: Record<string, string> = {
  "dev-1": "db-primary-01", "dev-empty": "Empty host", "dev-denied": "Denied host",
  "dev-slow": "Slow host", "dev-fast": "Fast host", "dev-3": "Idle host", hub: "Hub",
};
const resolveEndpoint = vi.hoisted(() => vi.fn());
vi.mock("./dataflows-api", async original => ({ ...(await original()), resolveDataflowEndpoint: resolveEndpoint }));

const selector = { object_type: "dcim.device" as const, object_id: "dev-1", address_mode: "default" as const, ipaddresses: [] };
const response: DataflowEndpointResponse = { ...selector, label: "db-primary-01" };

function permissions(scopeKey: string, canRead = true): PermissionsValue {
  return {
    roles: [], isAdmin: false, userId: scopeKey, scopeKey,
    can: (action, resource) => canRead && action === "READ" && resource === "INVENTORY",
    canAny: () => false, hasRole: () => false,
  };
}

function resolution(member: string, cidr: string): DataflowEndpointResolution {
  return {
    endpoint: response,
    members: [{ host: { object_type: "dcim.device", object_id: "dev-1", label: member }, addresses: [{ cidr, vrf_id: null }], diagnostics: [] }],
    addresses: [{ cidr, vrf_id: null }], ipaddresses: [], default_ipaddresses: [], diagnostics: [],
  };
}

function client() {
  return new QueryClient({ defaultOptions: { queries: { retry: false } } });
}

describe("dataflow endpoint resolution authorization scope", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    getRow.mockImplementation((_entity: string, id: string) => Promise.resolve({ resource: { id, name: ROW_NAMES[id] ?? id, type: "device" }, raw: {} }));
  });

  it("does not show a previous scope's members and CIDRs while the new scope fetches or fails", async () => {
    const store = client();
    let phase: "a" | "b" = "a";
    const pending: { reject: (error: Error) => void } = { reject: () => {} };
    resolveEndpoint.mockImplementation(() => phase === "a"
      ? Promise.resolve(resolution("Scope A member", "10.10.0.1/32"))
      : new Promise<DataflowEndpointResolution>((_, reject) => { pending.reject = reject; }));

    const tree = (scope: PermissionsValue) => <QueryClientProvider client={store}>
      <PermissionsContext.Provider value={scope}><DataflowEndpointMembers value={selector} label="Source" /></PermissionsContext.Provider>
    </QueryClientProvider>;

    const { rerender } = render(tree(permissions("scope-a")));
    expect(await screen.findByText("Scope A member")).toBeInTheDocument();
    expect(screen.getByText("10.10.0.1/32 · Default VRF")).toBeInTheDocument();

    phase = "b";
    rerender(tree(permissions("scope-b")));
    expect(await screen.findByText("Resolving inventory members and addresses…")).toBeInTheDocument();
    expect(screen.queryByText("Scope A member")).not.toBeInTheDocument();
    expect(screen.queryByText("10.10.0.1/32 · Default VRF")).not.toBeInTheDocument();

    pending.reject(new Error("forbidden"));
    expect(await screen.findByRole("alert")).toHaveTextContent("Could not resolve this endpoint");
    expect(screen.queryByText("Scope A member")).not.toBeInTheDocument();
    expect(screen.queryByText("10.10.0.1/32 · Default VRF")).not.toBeInTheDocument();
  });

  it("fails closed without inventory read access even in the same scope", async () => {
    const store = client();
    resolveEndpoint.mockResolvedValue(resolution("Cached member", "10.0.0.9/32"));
    const tree = (scope: PermissionsValue) => <QueryClientProvider client={store}>
      <PermissionsContext.Provider value={scope}><DataflowEndpointMembers value={selector} label="Source" /></PermissionsContext.Provider>
    </QueryClientProvider>;

    const { rerender } = render(tree(permissions("scope-read")));
    expect(await screen.findByText("Cached member")).toBeInTheDocument();

    rerender(tree(permissions("scope-read", false)));
    expect(await screen.findByRole("status")).toHaveTextContent("Endpoint membership is not available with the current session");
    expect(screen.queryByText("Cached member")).not.toBeInTheDocument();
    expect(screen.queryByText("10.0.0.9/32 · Default VRF")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
    expect(resolveEndpoint).toHaveBeenCalledTimes(1);
  });

  it("fails closed without an authorization context at all", () => {
    render(<QueryClientProvider client={client()}><DataflowEndpointMembers value={selector} label="Source" /></QueryClientProvider>);
    expect(screen.getByRole("status")).toHaveTextContent("Endpoint membership is not available with the current session");
    expect(screen.queryByText("Resolving inventory members and addresses…")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
    expect(resolveEndpoint).not.toHaveBeenCalled();
  });

  it("masks retained rows when the same-scope preview is reopened against a current denial", async () => {
    const store = client();
    let calls = 0;
    const pending: { reject: (error: Error) => void } = { reject: () => {} };
    resolveEndpoint.mockImplementation(() => {
      calls += 1;
      return calls === 1
        ? Promise.resolve(resolution("Cached member", "10.0.0.9/32"))
        : new Promise<DataflowEndpointResolution>((_, reject) => { pending.reject = reject; });
    });
    const tree = (open: boolean) => <QueryClientProvider client={store}>
      <PermissionsContext.Provider value={permissions("scope-a")}>
        <MemoryRouter initialEntries={["/inventory/dataflows?view=topology&focus=db"]}><DataflowEndpointPreview endpoint={response} open={open} onClose={() => {}} onCloseAutoFocus={() => {}} /></MemoryRouter>
      </PermissionsContext.Provider>
    </QueryClientProvider>;

    const { rerender } = render(tree(true));
    const dialog = await screen.findByRole("dialog", { name: "db-primary-01" });
    expect(await within(dialog).findByText("Cached member")).toBeInTheDocument();

    rerender(tree(false));
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());

    rerender(tree(true));
    const reopened = await screen.findByRole("dialog", { name: "db-primary-01" });
    expect(await within(reopened).findByText("Resolving inventory members and addresses…")).toBeInTheDocument();
    expect(within(reopened).queryByText("Cached member")).not.toBeInTheDocument();
    expect(within(reopened).queryByText("10.0.0.9/32 · Default VRF")).not.toBeInTheDocument();

    pending.reject(Object.assign(new Error("not found"), { status: 404 }));
    expect(await within(reopened).findByRole("alert")).toHaveTextContent("Could not resolve this endpoint");
    expect(within(reopened).queryByText("Cached member")).not.toBeInTheDocument();
    expect(calls).toBe(2);
  });

  it("rechecks a populated scope when the same open preview switches readers", async () => {
    const store = client();
    const pending: { resolve: (value: DataflowEndpointResolution) => void } = { resolve: () => {} };
    resolveEndpoint
      .mockResolvedValueOnce(resolution("Previously read by B", "10.0.0.2/32"))
      .mockResolvedValueOnce(resolution("Currently read by A", "10.0.0.1/32"))
      .mockImplementationOnce(() => new Promise<DataflowEndpointResolution>(resolve => { pending.resolve = resolve; }));
    const readB = render(<QueryClientProvider client={store}>
      <PermissionsContext.Provider value={permissions("scope-b")}>
        <DataflowEndpointMembers value={selector} label="Source" />
      </PermissionsContext.Provider>
    </QueryClientProvider>);
    expect(await screen.findByText("Previously read by B")).toBeInTheDocument();
    readB.unmount();

    const tree = (scope: PermissionsValue) => <QueryClientProvider client={store}>
      <PermissionsContext.Provider value={scope}>
        <MemoryRouter initialEntries={["/inventory/dataflows?view=topology&focus=db"]}><DataflowEndpointPreview endpoint={response} open onClose={() => {}} onCloseAutoFocus={() => {}} /></MemoryRouter>
      </PermissionsContext.Provider>
    </QueryClientProvider>;
    const { rerender } = render(tree(permissions("scope-a")));
    expect(await screen.findByText("Currently read by A")).toBeInTheDocument();
    rerender(tree(permissions("scope-b")));
    expect(screen.queryByText("Currently read by A")).not.toBeInTheDocument();
    expect(screen.queryByText("Previously read by B")).not.toBeInTheDocument();
    await waitFor(() => expect(resolveEndpoint).toHaveBeenCalledTimes(3));
    pending.resolve(resolution("Currently read by B", "10.0.0.3/32"));
    expect(await screen.findByText("Currently read by B")).toBeInTheDocument();
  });

  it("hides the applied mode as well as members after a confirmed preview is denied", async () => {
    const store = client();
    resolveEndpoint
      .mockResolvedValueOnce(resolution("Prior member", "10.0.0.1/32"))
      .mockRejectedValueOnce(Object.assign(new Error("not found"), { status: 404 }))
      .mockResolvedValueOnce(resolution("Current member", "10.0.0.2/32"));
    render(<QueryClientProvider client={store}>
      <PermissionsContext.Provider value={permissions("scope-a")}>
        <MemoryRouter initialEntries={["/inventory/dataflows?view=topology&focus=db"]}><DataflowEndpointPreview endpoint={response} open onClose={() => {}} onCloseAutoFocus={() => {}} /></MemoryRouter>
      </PermissionsContext.Provider>
    </QueryClientProvider>);
    expect(await screen.findByText("Prior member")).toBeInTheDocument();
    expect(screen.getByText("Applied address mode")).toBeInTheDocument();

    await act(async () => { await store.invalidateQueries({ queryKey: ["inventory", "dataflow-resolution"] }); });
    expect(await screen.findByRole("alert")).toHaveTextContent("Could not resolve this endpoint");
    expect(screen.queryByText("Prior member")).not.toBeInTheDocument();
    expect(screen.queryByText("Applied address mode")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("Current member")).toBeInTheDocument();
    expect(screen.getByText("Applied address mode")).toBeInTheDocument();
  });

  it("dedupes two consumers of the same selector and scope into one request", async () => {
    const store = client();
    resolveEndpoint.mockResolvedValue(resolution("Shared member", "10.0.0.7/32"));
    render(<QueryClientProvider client={store}>
      <PermissionsContext.Provider value={permissions("scope-a")}>
        <DataflowEndpointMembers value={selector} label="Source" />
        <DataflowEndpointMembers value={selector} label="Destination" />
      </PermissionsContext.Provider>
    </QueryClientProvider>);
    expect(await screen.findAllByText("Shared member")).toHaveLength(2);
    expect(resolveEndpoint).toHaveBeenCalledTimes(1);
  });
});
