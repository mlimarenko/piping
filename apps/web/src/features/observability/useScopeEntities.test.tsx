import { act, renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";
import "@/shared/i18n";
import type { Resource } from "@/shared/api/types";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { ApiError } from "@/shared/api/client";
import { CONNECTION_TARGETS_QUERY_KEY } from "@/features/connections/api";
import { useScopeEntities } from "./useScopeEntities";

const api = vi.hoisted(() => ({ listAllResources: vi.fn(), listConnectionTargets: vi.fn() }));
const relations = vi.hoisted(() => ({
  requests: [] as Array<{ entity: string; id: string }>,
  enabled: false,
  resources: new Map<string, Resource>(),
}));
vi.mock("@/features/inventory/api", () => ({ listAllResources: api.listAllResources }));
vi.mock("@/features/inventory/relationLabels", () => ({
  inventoryRelationKey: (entity: string, id: string) => `${entity}:${id}`,
  useInventoryRelations: (refs: Array<{ entity: string; id: string }>, enabled: boolean) => {
    relations.requests = refs;
    relations.enabled = enabled;
    return relations.resources;
  },
}));
vi.mock("@/features/connections/api", () => ({ CONNECTION_TARGETS_QUERY_KEY: ["connections", "targets"], listConnectionTargets: api.listConnectionTargets }));
const ipAddress = (id: string, address: string, vrf: string): Resource => ({
  id,
  name: address,
  type: "ip_address",
  dnsName: "db.example",
  primaryIp: address,
  site: "ams",
  vrf,
  vrfName: vrf,
});
beforeEach(() => {
  vi.resetAllMocks();
  relations.requests = [];
  relations.enabled = false;
  relations.resources = new Map();
  api.listAllResources.mockImplementation(() => Promise.resolve(Array.from({ length: 1001 }, (_, index) => ({ id: `dict-${index}`, name: `Synthetic dictionary ${index}` }))));
  api.listConnectionTargets.mockResolvedValue({ items: [
    { id: "target-first", name: "Synthetic duplicate", targetKind: "device", primaryIp: "192.0.2.1" },
    { id: "target-last", name: "Synthetic duplicate", targetKind: "virtual_machine", primaryIp: "192.0.2.2" },
  ] });
});
function setup(includeConnectionTargets = false, allowed = true, ipAddressIds?: string[]) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const wrapper = ({ children }: { children: ReactNode }) => <QueryClientProvider client={client}><PermissionsContext.Provider value={{ roles: [], isAdmin: false, can: () => allowed, canAny: () => allowed, hasRole: () => false, userId: null, scopeKey: `test:scope-entities:${allowed}` }}>{children}</PermissionsContext.Provider></QueryClientProvider>;
  const hook = renderHook(() => useScopeEntities("All matching targets", { includeConnectionTargets, ipAddressIds }), { wrapper });
  return { ...hook, client, revoke: () => { allowed = false; hook.rerender(); } };
}
it("resolves dictionaries after the old first-1000 bound without requesting target inventory", async () => {
  const { result } = setup();
  await waitFor(() => expect(result.current.resolveName("site", "dict-1000")).toBe("Synthetic dictionary 1000"));
  expect(result.current.resolveName("ip_address", "dict-1000")).toBe("Name unavailable");
  await waitFor(() => expect(api.listAllResources).toHaveBeenCalledTimes(3));
  const requestedEntities = api.listAllResources.mock.calls.map(([entity]) => entity);
  expect(requestedEntities).toEqual(expect.arrayContaining(["Sites", "Tenants", "Device Roles"]));
  expect(requestedEntities).not.toContain("IP Addresses");
  expect(result.current.optionsByScope.ip_address).toEqual([]);
  expect(api.listConnectionTargets).not.toHaveBeenCalled();
});
it("uses the canonical complete target cache and disambiguates duplicate names", async () => {
  const { result, client, revoke } = setup(true);
  await waitFor(() => expect(result.current.resolveName("connection_target", "target-last")).toContain("192.0.2.2"));
  expect(result.current.resolveName("connection_target", "target-first")).toContain("device");
  expect(client.getQueryData(CONNECTION_TARGETS_QUERY_KEY)).toBeDefined();
  expect(result.current.optionsByScope.connection_target).toEqual([]);
  revoke();
  expect(result.current.resolveName("connection_target", "target-last")).toBe("Name unavailable");
});
it("does not request denied target names and treats lookup failure as unavailable", async () => {
  const denied = setup(true, false);
  expect(denied.result.current.resolveName("connection_target", "target-first")).toContain("Name unavailable");
  expect(api.listConnectionTargets).not.toHaveBeenCalled();
  denied.unmount();
  api.listConnectionTargets.mockRejectedValue(new Error("denied fixture"));
  const failed = setup(true);
  await act(async () => { await failed.client.invalidateQueries({ queryKey: CONNECTION_TARGETS_QUERY_KEY }); });
  await waitFor(() => expect(api.listConnectionTargets).toHaveBeenCalled());
  expect(failed.result.current.resolveName("connection_target", "target-first")).toBe("Name unavailable");
});
it("reads no IP reference until a current row references one", () => {
  const { result } = setup();
  expect(relations.requests).toEqual([]);
  expect(result.current.resolveName("ip_address", "ip-any")).toBe("Name unavailable");
});
it("resolves a referenced readable IP with its VRF and reads each distinct id once", async () => {
  relations.resources.set("IP Addresses:ip-blue", ipAddress("ip-blue", "192.0.2.10/24", "vrf-blue"));
  const { result } = setup(false, true, ["ip-blue", "ip-blue", ""]);
  await waitFor(() => expect(result.current.resolveName("ip_address", "ip-blue")).toContain("vrf-blue"));
  expect(result.current.resolveName("ip_address", "ip-blue")).toContain("192.0.2.10/24");
  expect(result.current.resolveName("ip_address", "ip-blue")).toContain("db.example");
  expect(relations.requests).toEqual([{ entity: "IP Addresses", id: "ip-blue" }]);
  expect(relations.enabled).toBe(true);
  const requestedEntities = api.listAllResources.mock.calls.map(([entity]) => entity);
  expect(requestedEntities).not.toContain("IP Addresses");
});
it("keeps the unavailable fallback for a missing or unreadable IP reference", async () => {
  relations.resources.set("IP Addresses:ip-blue", ipAddress("ip-blue", "192.0.2.10/24", "vrf-blue"));
  const { result } = setup(false, true, ["ip-deleted"]);
  await waitFor(() => expect(relations.requests).toEqual([{ entity: "IP Addresses", id: "ip-deleted" }]));
  expect(result.current.resolveName("ip_address", "ip-deleted")).toBe("Name unavailable");
});
it("ignores a cached IP label once READ INVENTORY is removed", () => {
  relations.resources.set("IP Addresses:ip-blue", ipAddress("ip-blue", "192.0.2.10/24", "vrf-blue"));
  const { result } = setup(false, false, ["ip-blue"]);
  expect(relations.enabled).toBe(false);
  expect(result.current.resolveName("ip_address", "ip-blue")).toBe("Name unavailable");
});

/**
 * Permission-aware setup for the dictionary reads. The `can` closure reads the
 * current predicate, so a test can revoke a permission and re-render the hook
 * with the same cache.
 */
function setupPermission(
  can: (action: string, resource: string) => boolean,
  options: { includeConnectionTargets?: boolean; prewarm?: (client: QueryClient) => void } = {},
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  options.prewarm?.(client);
  let current = can;
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider
        value={{
          roles: [],
          isAdmin: false,
          can: (action, resource) => current(action, resource),
          canAny: () => false,
          hasRole: () => false,
          userId: null,
          scopeKey: "test:scope-dictionaries",
        }}
      >
        {children}
      </PermissionsContext.Provider>
    </QueryClientProvider>
  );
  const hook = renderHook(
    () => useScopeEntities("All matching targets", { includeConnectionTargets: options.includeConnectionTargets }),
    { wrapper },
  );
  return {
    ...hook,
    client,
    setCan: (next: (action: string, resource: string) => boolean) => {
      current = next;
      hook.rerender();
    },
  };
}

it("makes no Inventory or target request for a Monitoring-only reader", () => {
  const { result } = setupPermission((action, resource) => action === "READ" && resource === "MONITORING");

  expect(api.listAllResources).not.toHaveBeenCalled();
  expect(api.listConnectionTargets).not.toHaveBeenCalled();
  expect(result.current.optionsByScope).toEqual({ site: [], tenant: [], role: [], connection_target: [], ip_address: [] });
  expect(result.current.resolveName("site", "site-1")).toBe("Name unavailable");
  // A disabled dictionary query stays idle; it must not read as loading.
  expect(result.current.isPending).toBe(false);
});

it("drops cached dictionary labels when READ INVENTORY is revoked", async () => {
  const { result, setCan } = setupPermission((action, resource) => action === "READ" && resource === "INVENTORY");

  await waitFor(() => expect(result.current.resolveName("site", "dict-1")).toBe("Synthetic dictionary 1"));
  expect(result.current.optionsByScope.site).toHaveLength(1001);

  act(() => setCan(() => false));

  expect(result.current.optionsByScope.site).toEqual([]);
  expect(result.current.resolveName("site", "dict-1")).toBe("Name unavailable");
  expect(result.current.isPending).toBe(false);
});

it("drops cached dictionary labels when the enabled read returns 403", async () => {
  api.listAllResources.mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
  const { result } = setupPermission((action, resource) => action === "READ" && resource === "INVENTORY", {
    prewarm: (client) => {
      // Stale prewarm so the enabled query still refetches into the 403.
      client.setQueryData(
        ["observability", "scope-entity", "Sites"],
        [{ id: "site-1", name: "Cached site" }],
        { updatedAt: Date.now() - 120_000 },
      );
    },
  });

  await waitFor(() => expect(api.listAllResources).toHaveBeenCalled());
  await waitFor(() => expect(result.current.optionsByScope.site).toEqual([]));
  expect(result.current.resolveName("site", "site-1")).toBe("Name unavailable");
  expect(result.current.isPending).toBe(false);
});
