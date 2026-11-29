import { render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import { AccessDataProvider, useAccessData } from "./AccessDataContext";
import type * as AccessApi from "@/features/access-control/api";
import type * as InventoryApi from "@/features/inventory/api";
import type { Capability, CurrentUser } from "@/features/auth/api";
import { buildPermissions, PermissionsContext } from "@/shared/auth/permissionsContext";

/* The provider owns the access-directory read set: the unfiltered users,
 * groups, roles, policies and role-assignment lists plus the filtered Inventory
 * Sites/Tenants reference lists and the authenticated-only vocabulary. This
 * test drives the real provider against mocked API boundaries and the real
 * capability builder, so a partial-role reader is proven to fetch only what its
 * server-owned entry decisions allow — and to lose cached names when a role is
 * taken away. */

const apiMock = vi.hoisted(() => ({
  listAllUsers: vi.fn(),
  listAllGroups: vi.fn(),
  listAllRoles: vi.fn(),
  listPolicies: vi.fn(),
  listGrants: vi.fn(),
  getAccessVocabulary: vi.fn(),
  listResources: vi.fn(),
}));

vi.mock("@/features/access-control/api", async (importOriginal) => ({
  ...(await importOriginal<typeof AccessApi>()),
  listAllUsers: apiMock.listAllUsers,
  listAllGroups: apiMock.listAllGroups,
  listAllRoles: apiMock.listAllRoles,
  listPolicies: apiMock.listPolicies,
  listGrants: apiMock.listGrants,
  getAccessVocabulary: apiMock.getAccessVocabulary,
}));

vi.mock("@/features/inventory/api", async (importOriginal) => ({
  ...(await importOriginal<typeof InventoryApi>()),
  listResources: apiMock.listResources,
}));

function Probe() {
  const {
    users,
    groups,
    roles,
    policies,
    grants,
    availableSites,
    availableTenants,
    isPending,
  } = useAccessData();
  return (
    <>
      <span data-testid="users">{users.map((u) => u.username).join(",")}</span>
      <span data-testid="groups">{groups.map((g) => g.name).join(",")}</span>
      <span data-testid="roles">{roles.map((r) => r.name).join(",")}</span>
      <span data-testid="policies">{policies.map((p) => p.name).join(",")}</span>
      <span data-testid="grants">{String(grants.length)}</span>
      <span data-testid="sites">{availableSites.join(",")}</span>
      <span data-testid="tenants">{availableTenants.join(",")}</span>
      {/* Reference lookups stay addressable (empty arrays, not undefined) so the
          policy/grant editors keep their shapes without loaded names. */}
      <span data-testid="lookups">
        {`users=${users.length};groups=${groups.length};roles=${roles.length}`}
      </span>
      <span data-testid="pending">{isPending ? "pending" : "idle"}</span>
    </>
  );
}

const capability = (
  action: Capability["action"],
  resourceType: Capability["resourceType"],
): Capability => ({ action, resourceType });

function reader(capabilities: Capability[], uiCapabilities: Capability[]): CurrentUser {
  return {
    id: "6f1c1a7e-0000-4000-8000-000000000001",
    username: "reader",
    email: "reader@example.test",
    roles: [],
    capabilities,
    uiCapabilities,
  };
}

function renderWith(user: CurrentUser) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const tree = (who: CurrentUser) => (
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider value={buildPermissions(who)}>
        <AccessDataProvider>
          <Probe />
        </AccessDataProvider>
      </PermissionsContext.Provider>
    </QueryClientProvider>
  );
  const view = render(tree(user));
  return { ...view, client, tree };
}

beforeEach(() => {
  vi.clearAllMocks();
  apiMock.listAllUsers.mockResolvedValue([{ id: "u1", username: "alice" }]);
  apiMock.listAllGroups.mockResolvedValue([{ id: "g1", name: "sre" }]);
  apiMock.listAllRoles.mockResolvedValue([{ id: "r1", name: "operators", policyCount: 0 }]);
  apiMock.listPolicies.mockResolvedValue({ items: [{ id: "p1", name: "allow-read" }], total: 1 });
  apiMock.listGrants.mockResolvedValue({ items: [{ id: "a1", role: "r1" }], total: 1 });
  apiMock.getAccessVocabulary.mockResolvedValue({ actions: [], resources: [], inventory_types: [] });
  apiMock.listResources.mockImplementation((resource: string) =>
    Promise.resolve({
      items: [resource === "Sites" ? { id: "s1", name: "dc-1" } : { id: "t1", name: "acme" }],
      total: 1,
    }),
  );
});

describe("AccessDataProvider access-directory read set", () => {
  it("loads only users and the vocabulary for a users-only reader", async () => {
    renderWith(reader([], [capability("READ", "USER")]));

    await waitFor(() => expect(screen.getByTestId("users")).toHaveTextContent("alice"));
    await waitFor(() => expect(screen.getByTestId("pending")).toHaveTextContent("idle"));

    expect(apiMock.listAllUsers).toHaveBeenCalledTimes(1);
    expect(apiMock.listAllGroups).not.toHaveBeenCalled();
    expect(apiMock.listAllRoles).not.toHaveBeenCalled();
    expect(apiMock.listPolicies).not.toHaveBeenCalled();
    expect(apiMock.listGrants).not.toHaveBeenCalled();
    expect(apiMock.listResources).not.toHaveBeenCalled();
    // The policy/check vocabulary is authenticated-only, not directory-gated.
    await waitFor(() => expect(apiMock.getAccessVocabulary).toHaveBeenCalledTimes(1));

    expect(screen.getByTestId("roles")).toHaveTextContent(/^$/);
    expect(screen.getByTestId("policies")).toHaveTextContent(/^$/);
    expect(screen.getByTestId("grants")).toHaveTextContent(/^0$/);
    expect(screen.getByTestId("sites")).toHaveTextContent(/^$/);
    expect(screen.getByTestId("tenants")).toHaveTextContent(/^$/);
  });

  it("loads roles and role assignments for a roles-only reader", async () => {
    renderWith(reader([], [capability("READ", "ROLE")]));

    await waitFor(() => expect(screen.getByTestId("roles")).toHaveTextContent("operators"));
    await waitFor(() => expect(screen.getByTestId("pending")).toHaveTextContent("idle"));

    expect(apiMock.listAllRoles).toHaveBeenCalledTimes(1);
    expect(apiMock.listGrants).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("grants")).toHaveTextContent(/^1$/);
    expect(apiMock.listAllUsers).not.toHaveBeenCalled();
    expect(apiMock.listAllGroups).not.toHaveBeenCalled();
    expect(apiMock.listPolicies).not.toHaveBeenCalled();
    expect(apiMock.listResources).not.toHaveBeenCalled();
  });

  it("loads policies for a policy-only reader and keeps reference lookups empty", async () => {
    renderWith(reader([], [capability("READ", "POLICY")]));

    await waitFor(() => expect(screen.getByTestId("policies")).toHaveTextContent("allow-read"));
    await waitFor(() => expect(screen.getByTestId("pending")).toHaveTextContent("idle"));

    expect(apiMock.listPolicies).toHaveBeenCalledTimes(1);
    expect(apiMock.listAllUsers).not.toHaveBeenCalled();
    expect(apiMock.listAllGroups).not.toHaveBeenCalled();
    expect(apiMock.listAllRoles).not.toHaveBeenCalled();
    expect(apiMock.listGrants).not.toHaveBeenCalled();
    expect(apiMock.listResources).not.toHaveBeenCalled();
    // The subject/role references the editor addresses are still present.
    expect(screen.getByTestId("lookups")).toHaveTextContent("users=0;groups=0;roles=0");
    // Catalogs come from the authenticated vocabulary, not the access lists.
    await waitFor(() => expect(apiMock.getAccessVocabulary).toHaveBeenCalledTimes(1));
  });

  it("loads Inventory Sites/Tenants for a reader whose Inventory access is object-scoped", async () => {
    renderWith(reader([capability("READ", "INVENTORY")], []));

    await waitFor(() => expect(screen.getByTestId("sites")).toHaveTextContent("dc-1"));
    await waitFor(() => expect(screen.getByTestId("tenants")).toHaveTextContent("acme"));
    await waitFor(() => expect(screen.getByTestId("pending")).toHaveTextContent("idle"));

    // Both are filtered reads; the backend decides which rows are visible.
    expect(apiMock.listResources).toHaveBeenCalledWith("Sites");
    expect(apiMock.listResources).toHaveBeenCalledWith("Tenants");
    expect(apiMock.listAllUsers).not.toHaveBeenCalled();
    expect(apiMock.listAllGroups).not.toHaveBeenCalled();
    expect(apiMock.listAllRoles).not.toHaveBeenCalled();
    expect(apiMock.listPolicies).not.toHaveBeenCalled();
    expect(apiMock.listGrants).not.toHaveBeenCalled();
  });

  it("drops cached names when entry access is withdrawn, without refetching or loading forever", async () => {
    const broad = reader(
      [capability("READ", "INVENTORY")],
      [
        capability("READ", "USER"),
        capability("READ", "GROUP"),
        capability("READ", "ROLE"),
        capability("READ", "POLICY"),
      ],
    );
    const { rerender, tree } = renderWith(broad);

    await waitFor(() => expect(screen.getByTestId("users")).toHaveTextContent("alice"));
    await waitFor(() => expect(screen.getByTestId("sites")).toHaveTextContent("dc-1"));
    await waitFor(() => expect(screen.getByTestId("pending")).toHaveTextContent("idle"));
    expect(screen.getByTestId("roles")).toHaveTextContent("operators");
    expect(screen.getByTestId("policies")).toHaveTextContent("allow-read");

    // Same QueryClient: the entry lists are cached and now disabled.
    rerender(tree(reader([], [])));

    await waitFor(() => expect(screen.getByTestId("pending")).toHaveTextContent("idle"));
    expect(screen.getByTestId("users")).toHaveTextContent(/^$/);
    expect(screen.getByTestId("groups")).toHaveTextContent(/^$/);
    expect(screen.getByTestId("roles")).toHaveTextContent(/^$/);
    expect(screen.getByTestId("policies")).toHaveTextContent(/^$/);
    expect(screen.getByTestId("grants")).toHaveTextContent(/^0$/);
    expect(screen.getByTestId("sites")).toHaveTextContent(/^$/);
    expect(screen.getByTestId("tenants")).toHaveTextContent(/^$/);

    // Disabled queries neither refetch nor expose their cached rows.
    expect(apiMock.listAllUsers).toHaveBeenCalledTimes(1);
    expect(apiMock.listAllGroups).toHaveBeenCalledTimes(1);
    expect(apiMock.listAllRoles).toHaveBeenCalledTimes(1);
    expect(apiMock.listPolicies).toHaveBeenCalledTimes(1);
    expect(apiMock.listGrants).toHaveBeenCalledTimes(1);
    expect(apiMock.listResources).toHaveBeenCalledTimes(2);
  });
});
