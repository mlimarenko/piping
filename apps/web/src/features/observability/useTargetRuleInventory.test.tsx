import { renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { ApiError } from "@/shared/api/client";
import {
  useTargetRuleInventoryNames,
  useTargetRuleInventoryOptions,
} from "./useTargetRuleInventory";
import { targetRuleInventoryOptionKey, targetRuleInventoryValueKey } from "./targetRuleQueries";

/* The matcher pickers publish a bounded Inventory page and resolve chosen ids to
 * names. Both surfaces must follow the same permission contract as the read:
 * no request without READ INVENTORY, and no cached option or name republished
 * after the server answers 403. */

const api = vi.hoisted(() => ({ listResources: vi.fn(), getResource: vi.fn() }));
vi.mock("@/features/inventory/api", () => ({
  listResources: api.listResources,
  getResource: api.getResource,
}));

beforeEach(() => {
  vi.resetAllMocks();
  api.listResources.mockResolvedValue({ items: [{ id: "site-1", name: "Main site" }], total: 3 });
  api.getResource.mockResolvedValue({ id: "site-1", name: "Main site" });
});

function setup<T>(
  hook: () => T,
  can: (action: string, resource: string) => boolean,
  prewarm?: (client: QueryClient) => void,
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  prewarm?.(client);
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider
        value={{
          roles: [],
          userId: null,
          scopeKey: "test:permissions",
          isAdmin: false,
          can: (action, resource) => can(action, resource),
          canAny: () => false,
          hasRole: () => false,
        }}
      >
        {children}
      </PermissionsContext.Provider>
    </QueryClientProvider>
  );
  return { client, ...renderHook(hook, { wrapper }) };
}

const inventoryRead = (action: string, resource: string) => action === "READ" && resource === "INVENTORY";

it("makes no request and reports no options for a reader without READ INVENTORY", () => {
  const { result } = setup(
    () => useTargetRuleInventoryOptions("site_id", { search: "", enabled: true }),
    (action, resource) => action === "READ" && resource === "MONITORING",
  );

  expect(api.listResources).not.toHaveBeenCalled();
  expect(result.current.items).toEqual([]);
  expect(result.current.total).toBe(0);
  expect(result.current.canRead).toBe(false);
  expect(result.current.isPending).toBe(false);
});

it("publishes the bounded page and honest total for a permitted reader", async () => {
  const { result } = setup(
    () => useTargetRuleInventoryOptions("site_id", { search: "", enabled: true }),
    inventoryRead,
  );

  await waitFor(() => expect(result.current.items).toEqual([
    { id: "site-1", label: "Main site", searchText: "site-1" },
  ]));
  expect(result.current.total).toBe(3);
  expect(result.current.canRead).toBe(true);
  expect(result.current.isPending).toBe(false);
});

it("does not stay pending while the picker is closed", () => {
  const { result } = setup(
    () => useTargetRuleInventoryOptions("site_id", { search: "", enabled: false }),
    inventoryRead,
  );

  expect(api.listResources).not.toHaveBeenCalled();
  expect(result.current.items).toEqual([]);
  expect(result.current.isPending).toBe(false);
});

it("drops cached options and total when the enabled read returns 403", async () => {
  api.listResources.mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
  const { result } = setup(
    () => useTargetRuleInventoryOptions("site_id", { search: "", enabled: true }),
    inventoryRead,
    (client) => {
      // Stale prewarm so the enabled read still runs and returns its 403.
      client.setQueryData(
        targetRuleInventoryOptionKey("Sites", ""),
        { items: [{ id: "site-1", name: "Cached site" }], total: 1 },
        { updatedAt: Date.now() - 120_000 },
      );
    },
  );

  await waitFor(() => expect(api.listResources).toHaveBeenCalled());
  await waitFor(() => expect(result.current.canRead).toBe(false));
  expect(result.current.items).toEqual([]);
  expect(result.current.total).toBe(0);
  expect(result.current.isPending).toBe(false);
  expect(result.current.isError).toBe(false);
});

it("resolves a chosen id through the canonical detail read", async () => {
  const { result } = setup(
    () => useTargetRuleInventoryNames([{ field: "site_id", ids: ["site-1"] }]),
    inventoryRead,
  );

  await waitFor(() => expect(result.current.resolve("site_id", "site-1")).toBe("Main site"));
  expect(result.current.denied).toBe(false);
});

it("drops a cached name when the detail read returns 403", async () => {
  api.getResource.mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
  const { result } = setup(
    () => useTargetRuleInventoryNames([{ field: "site_id", ids: ["site-1"] }]),
    inventoryRead,
    (client) => {
      client.setQueryData(
        targetRuleInventoryValueKey("site_id", "site-1"),
        { id: "site-1", name: "Cached site" },
        { updatedAt: Date.now() - 120_000 },
      );
    },
  );

  await waitFor(() => expect(api.getResource).toHaveBeenCalled());
  await waitFor(() => expect(result.current.resolve("site_id", "site-1")).toBeUndefined());
});
