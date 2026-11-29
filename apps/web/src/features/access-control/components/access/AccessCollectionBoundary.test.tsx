import { fireEvent, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import { render } from "@/test/pageChrome";
import { AccessCollectionBoundary } from "./AccessCollectionBoundary";
import { AccessDataProvider, useAccessData } from "./AccessDataContext";
import { USERS_QUERY_KEY } from "@/features/access-control/api";
import type * as AccessApi from "@/features/access-control/api";
import type * as InventoryApi from "@/features/inventory/api";
import type { Capability, CurrentUser } from "@/features/auth/api";
import { ApiError } from "@/shared/api/client";
import { buildPermissions, PermissionsContext } from "@/shared/auth/permissionsContext";

/* A 403 on an enabled collection and a transient failure must never reach the
 * user as an empty table. These tests drive the real provider and the real
 * boundary: the section renders its own loading/denied/error state, and the
 * collection's cached rows are cleared on a denial so no stale name survives a
 * revocation. */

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

function UsersTable() {
  const { users } = useAccessData();
  return (
    <table data-testid="users-table">
      <tbody>
        {users.map((user) => (
          <tr key={user.id}>
            <td>{user.username}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

/** Provider-level view outside the boundary: a denial must clear these names,
 *  not merely hide them by unmounting the table. */
function NamesProbe() {
  const { users, groups, roles } = useAccessData();
  return (
    <>
      <span data-testid="names-users">{users.map((u) => u.username).join(",")}</span>
      <span data-testid="names-groups">{groups.map((g) => g.name).join(",")}</span>
      <span data-testid="names-roles">{roles.map((r) => r.name).join(",")}</span>
    </>
  );
}

function Harness({ children }: { children: ReactNode }) {
  return (
    <>
      <NamesProbe />
      <AccessCollectionBoundary collection="users">
        {children}
      </AccessCollectionBoundary>
    </>
  );
}

/** A section body that would fetch and act if it mounted at all. */
function SectionBody() {
  return (
    <div>
      <UsersTable />
      <button type="button">child action</button>
    </div>
  );
}

const capability = (
  action: Capability["action"],
  resourceType: Capability["resourceType"],
): Capability => ({ action, resourceType });

function reader(entries: Capability[], anyScoped: Capability[] = []): CurrentUser {
  return {
    id: "6f1c1a7e-0000-4000-8000-000000000001",
    username: "reader",
    email: "reader@example.test",
    roles: [],
    capabilities: anyScoped,
    uiCapabilities: entries,
  };
}

function renderSection(user: CurrentUser, client = new QueryClient({ defaultOptions: { queries: { retry: false } } })) {
  const tree = (who: CurrentUser) => (
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider value={buildPermissions(who)}>
        <AccessDataProvider>
          <Harness>
            <SectionBody />
          </Harness>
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
  apiMock.listAllGroups.mockResolvedValue([]);
  apiMock.listAllRoles.mockResolvedValue([]);
  apiMock.listPolicies.mockResolvedValue({ items: [], total: 0 });
  apiMock.listGrants.mockResolvedValue({ items: [], total: 0 });
  apiMock.getAccessVocabulary.mockResolvedValue({ actions: [], resources: [], inventory_types: [] });
  apiMock.listResources.mockResolvedValue({ items: [], total: 0 });
});

describe("AccessCollectionBoundary", () => {
  it("shows denial and drops prewarmed cached users when the enabled read returns 403", async () => {
    apiMock.listAllUsers.mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    // Warmed by a previous session: the provider must not keep serving it.
    client.setQueryData(USERS_QUERY_KEY, [{ id: "u1", username: "alice" }]);

    renderSection(reader([capability("READ", "USER")]), client);

    await waitFor(() =>
      expect(screen.getByText("You don't have access to this section")).toBeInTheDocument(),
    );
    expect(apiMock.listAllUsers).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("users-table")).toBeNull();
    expect(screen.queryByRole("button", { name: "child action" })).toBeNull();
    // Cached names and label options are gone, not only visually hidden.
    expect(screen.getByTestId("names-users")).toHaveTextContent(/^$/);
    expect(screen.queryByText("alice")).toBeNull();
    // A denial is not a logout and not an empty result.
    expect(screen.queryByText("No results found")).toBeNull();
  });

  it("renders a retryable load error for a non-authorization failure", async () => {
    apiMock.listAllUsers.mockRejectedValue(new ApiError({ status: 500, message: "Backend exploded" }));

    renderSection(reader([capability("READ", "USER")]));

    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("Failed to load data"));
    expect(screen.getByRole("alert")).toHaveTextContent("Backend exploded");
    expect(screen.getByTestId("names-users")).toHaveTextContent(/^$/);
    expect(screen.queryByTestId("users-table")).toBeNull();
    expect(screen.queryByText("No results found")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /retry/i }));
    await waitFor(() => expect(apiMock.listAllUsers).toHaveBeenCalledTimes(2));
  });

  it("keeps the users table usable when an unrelated optional catalog fails", async () => {
    apiMock.listAllGroups.mockRejectedValue(new ApiError({ status: 500, message: "Group catalog down" }));

    renderSection(reader([capability("READ", "USER"), capability("READ", "GROUP")]));

    await waitFor(() => expect(screen.getByTestId("users-table")).toHaveTextContent("alice"));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByRole("button", { name: "child action" })).toBeInTheDocument();
    // The failed catalog contributes no rows; it does not poison the table.
    await waitFor(() => expect(apiMock.listAllGroups).toHaveBeenCalledTimes(1));
    expect(screen.getByTestId("names-groups")).toHaveTextContent(/^$/);
  });

  it("clears only the revoked collection and keeps other permitted catalogs loaded", async () => {
    apiMock.listAllRoles.mockResolvedValue([{ id: "r1", name: "operators", policyCount: 0 }]);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { rerender, tree } = renderSection(
      reader([capability("READ", "USER"), capability("READ", "ROLE")]),
      client,
    );

    await waitFor(() => expect(screen.getByTestId("users-table")).toHaveTextContent("alice"));
    await waitFor(() => expect(screen.getByTestId("names-roles")).toHaveTextContent("operators"));

    rerender(tree(reader([capability("READ", "USER")])));

    await waitFor(() => expect(screen.getByTestId("names-roles")).toHaveTextContent(/^$/));
    // The permitted collection keeps both its data and its section.
    expect(screen.getByTestId("users-table")).toHaveTextContent("alice");
    expect(screen.getByTestId("names-users")).toHaveTextContent("alice");
    expect(screen.queryByText("You don't have access to this section")).toBeNull();
    // Revoking one collection neither refetches nor rewrites the others.
    expect(apiMock.listAllUsers).toHaveBeenCalledTimes(1);
    expect(apiMock.listAllRoles).toHaveBeenCalledTimes(1);
  });
});
