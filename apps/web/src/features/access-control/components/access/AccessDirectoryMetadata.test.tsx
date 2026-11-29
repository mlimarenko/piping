import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import { buildPermissions, PermissionsContext } from "@/shared/auth/permissionsContext";
import type { Capability, CurrentUser } from "@/features/auth/api";
import type * as AccessApi from "@/features/access-control/api";
import { AccessDataProvider } from "./AccessDataContext";
import AccessUsers from "./AccessUsers";
import AccessGroups from "./AccessGroups";
import AccessRoles from "./AccessRoles";

/* Derived directory metadata — a user's roles, a group's assignment count, a
 * role's policy usage — comes from other collections. These tests drive the real
 * components behind the real provider with authoritative `buildPermissions`
 * metadata, so an unreadable dependency must produce an explicit unavailable
 * marker rather than an authoritative `0` / `—`, while a genuinely loaded empty
 * set keeps its normal marker. */

const api = vi.hoisted(() => ({
  listAllUsers: vi.fn(),
  listAllGroups: vi.fn(),
  listAllRoles: vi.fn(),
  listPolicies: vi.fn(),
  listGrants: vi.fn(),
  getAccessVocabulary: vi.fn(),
  listUsers: vi.fn(),
  listGroups: vi.fn(),
  listRoles: vi.fn(),
}));

vi.mock("@/features/access-control/api", async (importOriginal) => ({
  ...(await importOriginal<typeof AccessApi>()),
  listAllUsers: api.listAllUsers,
  listAllGroups: api.listAllGroups,
  listAllRoles: api.listAllRoles,
  listPolicies: api.listPolicies,
  listGrants: api.listGrants,
  getAccessVocabulary: api.getAccessVocabulary,
  listUsers: api.listUsers,
  listGroups: api.listGroups,
  listRoles: api.listRoles,
}));

vi.mock("@/shared/hooks/useTablePageSize", () => ({
  useTablePageSize: () => ({ value: 25, setValue: vi.fn(), isLoading: false }),
}));

const userRow = { id: "user-1", username: "alice", email: "alice@example.test", status: "active", authSource: "local", externalId: "" };
const groupRow = { id: "group-1", name: "sre", externalId: "" };
const roleRow = { id: "role-1", name: "operators", description: "", policyCount: 0 };

beforeEach(() => {
  vi.clearAllMocks();
  api.listAllUsers.mockResolvedValue([userRow]);
  api.listUsers.mockResolvedValue({ items: [userRow], total: 1 });
  api.listAllGroups.mockResolvedValue([groupRow]);
  api.listGroups.mockResolvedValue({ items: [groupRow], total: 1 });
  api.listAllRoles.mockResolvedValue([roleRow]);
  api.listRoles.mockResolvedValue({ items: [roleRow], total: 1 });
  api.listPolicies.mockResolvedValue({ items: [], total: 0 });
  api.listGrants.mockResolvedValue({ items: [], total: 0 });
  api.getAccessVocabulary.mockResolvedValue({ actions: [], resources: [], inventory_types: [] });
});

const capability = (
  action: Capability["action"],
  resourceType: Capability["resourceType"],
): Capability => ({ action, resourceType });

function reader(entries: Capability[]): CurrentUser {
  return {
    id: "6f1c1a7e-0000-4000-8000-000000000001",
    username: "reader",
    email: "reader@example.test",
    roles: [],
    capabilities: entries,
    uiCapabilities: entries,
  };
}

function renderConsumer(as: CurrentUser, ui: ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <MemoryRouter>
      <QueryClientProvider client={client}>
        <PermissionsContext.Provider value={buildPermissions(as)}>
          <AccessDataProvider>{ui}</AccessDataProvider>
        </PermissionsContext.Provider>
      </QueryClientProvider>
    </MemoryRouter>,
  );
}

const rowOf = async (text: string) => (await screen.findByText(text)).closest("tr")!;

describe("access directory derived metadata", () => {
  it("marks a user's roles unavailable for a users-only reader instead of '—'", async () => {
    renderConsumer(reader([capability("READ", "USER")]), <AccessUsers />);
    const row = await rowOf("alice");

    const unavailable = within(row).getByRole("note", { name: /role assignments aren't readable/i });
    expect(unavailable).not.toHaveAttribute("title");
    fireEvent.focus(unavailable);
    expect(await screen.findByRole("tooltip")).toHaveTextContent(/role assignments aren't readable/i);
    expect(within(row).queryByText("—")).toBeNull();
    // The dependency was never requested, so no stale list can stand in.
    expect(api.listGrants).not.toHaveBeenCalled();
    expect(api.listAllRoles).not.toHaveBeenCalled();
  });

  it("marks a group's assignment count unavailable for a groups-only reader instead of 0", async () => {
    renderConsumer(reader([capability("READ", "GROUP")]), <AccessGroups />);
    const row = await rowOf("sre");

    expect(within(row).getByRole("note", { name: /assignment count is unknown/i })).toBeInTheDocument();
    expect(within(row).queryByText("0")).toBeNull();
    expect(api.listGrants).not.toHaveBeenCalled();
  });

  it("marks a role's policy usage unavailable for a roles-only reader instead of 0", async () => {
    renderConsumer(reader([capability("READ", "ROLE")]), <AccessRoles />);
    const row = await rowOf("operators");

    expect(within(row).getByRole("note", { name: /policy usage is unknown/i })).toBeInTheDocument();
    expect(within(row).queryByText("0")).toBeNull();
    expect(api.listPolicies).not.toHaveBeenCalled();
  });

  it("keeps the known-empty role marker when assignments genuinely loaded empty", async () => {
    renderConsumer(
      reader([capability("READ", "USER"), capability("READ", "ROLE")]),
      <AccessUsers />,
    );
    const row = await rowOf("alice");

    await waitFor(() => expect(api.listGrants).toHaveBeenCalledTimes(1));
    expect(within(row).queryByRole("note")).toBeNull();
    expect(within(row).getByText("—")).toBeInTheDocument();
  });

  it("resolves a loaded role assignment to its role name", async () => {
    api.listGrants.mockResolvedValue({
      items: [{ id: "grant-1", role: "role-1", subjectType: "user", subject: userRow.id }],
      total: 1,
    });
    renderConsumer(
      reader([capability("READ", "USER"), capability("READ", "ROLE")]),
      <AccessUsers />,
    );
    const row = await rowOf("alice");

    expect(await within(row).findByText("operators")).toBeInTheDocument();
    expect(within(row).queryByRole("note")).toBeNull();
  });

  it("counts loaded group role grants by the group id rather than its display name", async () => {
    api.listGrants.mockResolvedValue({
      items: [{ id: "grant-1", role: roleRow.id, subjectType: "group", subject: groupRow.id }],
      total: 1,
    });
    renderConsumer(reader([capability("READ", "GROUP"), capability("READ", "ROLE")]), <AccessGroups />);
    const row = await rowOf(groupRow.name);
    expect(await within(row).findByText("1")).toBeInTheDocument();
    expect(screen.getByRole("columnheader", { name: /role grants/i })).toBeInTheDocument();
    expect(within(row).queryByRole("note")).toBeNull();
  });

  it("renders a genuine zero policy count when policies loaded empty", async () => {
    renderConsumer(
      reader([capability("READ", "ROLE"), capability("READ", "POLICY")]),
      <AccessRoles />,
    );
    const row = await rowOf("operators");

    await waitFor(() => expect(api.listPolicies).toHaveBeenCalledTimes(1));
    expect(within(row).queryByRole("note")).toBeNull();
    expect(within(row).getByRole("button", { name: /0 rules \(loaded\)/i })).toHaveTextContent("0");
  });

  it("renders a genuine zero assignment count when assignments loaded empty", async () => {
    renderConsumer(
      reader([capability("READ", "GROUP"), capability("READ", "ROLE")]),
      <AccessGroups />,
    );
    const row = await rowOf("sre");

    await waitFor(() => expect(api.listGrants).toHaveBeenCalledTimes(1));
    expect(within(row).queryByRole("note")).toBeNull();
    expect(within(row).getByText("0")).toBeInTheDocument();
  });
});
