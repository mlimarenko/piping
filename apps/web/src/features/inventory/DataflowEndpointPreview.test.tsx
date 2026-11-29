import { render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type * as InventoryApi from "./api";
import "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import type { DataflowEndpointResolution } from "./dataflows-api";
import DataflowEndpointPreview from "./DataflowEndpointPreview";


const getRow = vi.hoisted(() => vi.fn());
vi.mock("./api", async original => ({ ...(await original<typeof InventoryApi>()), getResourceWithRaw: getRow }));
const ROW_NAMES: Record<string, string> = {
  "dev-1": "db-primary-01", "dev-empty": "Empty host", "dev-denied": "Denied host",
  "dev-slow": "Slow host", "dev-fast": "Fast host", "dev-3": "Idle host", hub: "Hub",
};
const resolveEndpoint = vi.hoisted(() => vi.fn());
vi.mock("./dataflows-api", async original => ({ ...(await original()), resolveDataflowEndpoint: resolveEndpoint }));

type Selector = Parameters<typeof DataflowEndpointPreview>[0]["endpoint"];
type Resolution = DataflowEndpointResolution;

const selector = (object_type: "dcim.device" | "inventory.addressgroup", object_id: string, label: string, address_mode: "default" | "all" = "default"): Selector =>
  ({ object_type, object_id, label, address_mode, ipaddresses: [] });

const resolution = (endpoint: Selector, overrides: Partial<Resolution> = {}): Resolution => ({
  endpoint, members: [], addresses: [], ipaddresses: [], default_ipaddresses: [], diagnostics: [], ...overrides,
});

const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });

function preview(endpoint: Selector, open = true) {
  return <QueryClientProvider client={client}>
    <AllPermissions><MemoryRouter initialEntries={["/inventory/dataflows?view=topology&focus=db"]}><DataflowEndpointPreview endpoint={endpoint} open={open} onClose={vi.fn()} onCloseAutoFocus={vi.fn()} /></MemoryRouter></AllPermissions>
  </QueryClientProvider>;
}

describe("read-only endpoint preview", () => {
  beforeEach(() => {
    vi.clearAllMocks(); client.clear();
    getRow.mockImplementation((_entity: string, id: string) => Promise.resolve({ resource: { id, name: ROW_NAMES[id] ?? id, type: "device" }, raw: {} }));
  });

  it("separates the requested selector from the applied address mode and resolved members", async () => {
    const requested = selector("dcim.device", "dev-1", "db-primary-01", "all");
    resolveEndpoint.mockResolvedValue(resolution({ ...requested, address_mode: "default" }, {
      members: [{ host: { object_type: "dcim.device", object_id: "dev-1", label: "db-primary-01" }, addresses: [{ cidr: "192.0.2.21/32", vrf_id: "vrf-core" }], diagnostics: [] }],
      addresses: [{ cidr: "192.0.2.21/32", vrf_id: "vrf-core" }],
      diagnostics: [{ code: "inventory_excluded", message: "Some inventory members have no eligible chosen addresses" }],
    }));
    render(preview(requested));

    const dialog = await screen.findByRole("dialog", { name: "db-primary-01" });
    expect(within(dialog).getByText("Device · db-primary-01")).toBeInTheDocument();
    expect(within(dialog).getByText("All object addresses")).toBeInTheDocument();
    // The applied mode comes from the resolver echo, not from the requested selector.
    expect(await within(dialog).findByText("Applied address mode")).toBeInTheDocument();
    expect(within(dialog).getByText("Default addresses")).toBeInTheDocument();
    expect(within(dialog).getByText("192.0.2.21/32 · vrf-core")).toBeInTheDocument();
    expect(within(dialog).getByRole("list", { name: "Resolution diagnostics" })).toBeInTheDocument();
    // Flow transport/ports are not part of the read-only resolution.
    expect(within(dialog).queryByText("443")).not.toBeInTheDocument();
  });

  it("shows the existing empty and denied states without stale member rows", async () => {
    resolveEndpoint.mockResolvedValueOnce(resolution(selector("dcim.device", "dev-empty", "Empty host")));
    const first = render(preview(selector("dcim.device", "dev-empty", "Empty host")));
    expect(await screen.findByText("No known host members for this endpoint.")).toBeInTheDocument();
    first.unmount();

    resolveEndpoint.mockRejectedValueOnce(new Error("forbidden"));
    render(preview(selector("dcim.device", "dev-denied", "Denied host")));
    const dialog = await screen.findByRole("dialog", { name: "Denied host" });
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("Could not resolve this endpoint");
    expect(within(dialog).getByRole("button", { name: "Retry" })).toBeInTheDocument();
    expect(within(dialog).queryByRole("list", { name: /member hosts/ })).not.toBeInTheDocument();
  });

  it("keeps a late response for the previous selector out of the current one", async () => {
    const slow = selector("dcim.device", "dev-slow", "Slow host");
    const fast = selector("dcim.device", "dev-fast", "Fast host");
    const pending: { resolve: (value: Resolution) => void } = { resolve: () => {} };
    resolveEndpoint.mockImplementation((input: { object_id: string }) => input.object_id === "dev-slow"
      ? new Promise<Resolution>(resolve => { pending.resolve = resolve; })
      : Promise.resolve(resolution(fast, {
        members: [{ host: { object_type: "dcim.device", object_id: "dev-fast", label: "Fast member" }, addresses: [{ cidr: "192.0.2.99/32", vrf_id: null }], diagnostics: [] }],
        addresses: [{ cidr: "192.0.2.99/32", vrf_id: null }],
      })));

    const { rerender } = render(preview(slow));
    rerender(preview(fast));
    const dialog = await screen.findByRole("dialog", { name: "Fast host" });
    expect(await within(dialog).findByText("Fast member")).toBeInTheDocument();

    pending.resolve(resolution(slow, {
      members: [{ host: { object_type: "dcim.device", object_id: "dev-slow", label: "Slow member" }, addresses: [], diagnostics: [] }],
    }));
    await waitFor(() => expect(within(dialog).queryByText("Slow member")).not.toBeInTheDocument());
    expect(within(dialog).getByText("Fast member")).toBeInTheDocument();
  });

  it("does not resolve anything before an operator opens it", () => {
    render(preview(selector("dcim.device", "dev-3", "Idle host"), false));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(resolveEndpoint).not.toHaveBeenCalled();
  });
});
