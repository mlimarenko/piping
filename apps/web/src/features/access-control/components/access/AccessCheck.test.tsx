import { render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import { buildPermissions, PermissionsContext } from "@/shared/auth/permissionsContext";
import type { Capability, CurrentUser } from "@/features/auth/api";
import type * as AccessApi from "@/features/access-control/api";
import { AccessDataProvider } from "./AccessDataContext";
import AccessCheck from "./AccessCheck";

/* The evaluation route requires READ USER and READ POLICY, and the subject
 * catalog is the users directory. A reader missing either prerequisite must see
 * an explicit unavailable state — never a live empty subject picker implying
 * "no users exist" or an Evaluate button that cannot succeed. */

const api = vi.hoisted(() => ({
  listAllUsers: vi.fn(),
  listAllGroups: vi.fn(),
  listAllRoles: vi.fn(),
  listPolicies: vi.fn(),
  listGrants: vi.fn(),
  getAccessVocabulary: vi.fn(),
  checkAccess: vi.fn(),
}));

vi.mock("@/features/access-control/api", async (importOriginal) => ({
  ...(await importOriginal<typeof AccessApi>()),
  listAllUsers: api.listAllUsers,
  listAllGroups: api.listAllGroups,
  listAllRoles: api.listAllRoles,
  listPolicies: api.listPolicies,
  listGrants: api.listGrants,
  getAccessVocabulary: api.getAccessVocabulary,
  checkAccess: api.checkAccess,
}));

const userRow = { id: "user-1", username: "alice", email: "alice@example.test", status: "active", authSource: "local", externalId: "" };

beforeEach(() => {
  vi.clearAllMocks();
  api.listAllUsers.mockResolvedValue([userRow]);
  api.listAllGroups.mockResolvedValue([]);
  api.listAllRoles.mockResolvedValue([]);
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
    capabilities: [],
    uiCapabilities: entries,
  };
}

function renderCheck(as: CurrentUser, ui: ReactNode = <AccessCheck />) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <PermissionsContext.Provider value={buildPermissions(as)}>
        <AccessDataProvider>{ui}</AccessDataProvider>
      </PermissionsContext.Provider>
    </QueryClientProvider>,
  );
}

const subjectTrigger = () => screen.getByRole("combobox", { name: /^subject/i });
const evaluateButton = () => screen.getByRole("button", { name: /^evaluate$/i });

describe("AccessCheck prerequisites", () => {
  it("marks the subject catalog unavailable and disables evaluation for a policy-only reader", () => {
    renderCheck(reader([capability("READ", "POLICY")]));

    expect(screen.getByRole("note", { name: /user directory isn't readable/i })).toBeInTheDocument();
    expect(subjectTrigger()).toBeDisabled();
    expect(evaluateButton()).toBeDisabled();
    expect(screen.getByRole("alert")).toHaveTextContent(/user directory isn't readable/i);
    expect(api.listAllUsers).not.toHaveBeenCalled();
  });

  it("keeps the subject picker live but states that evaluation is unavailable without READ POLICY", async () => {
    renderCheck(reader([capability("READ", "USER")]));

    await waitFor(() => expect(api.listAllUsers).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(subjectTrigger()).toBeEnabled());
    expect(screen.queryByRole("note")).toBeNull();
    expect(screen.getByRole("alert")).toHaveTextContent(/policies aren't readable/i);
    expect(evaluateButton()).toBeDisabled();
    expect(api.listPolicies).not.toHaveBeenCalled();
  });

  it("offers a live subject picker when both prerequisites are readable", async () => {
    renderCheck(reader([capability("READ", "USER"), capability("READ", "POLICY")]));

    await waitFor(() => expect(api.listAllUsers).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(api.listPolicies).toHaveBeenCalledTimes(1));
    expect(screen.queryByRole("note")).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(subjectTrigger()).toBeEnabled();
    // No subject chosen yet: evaluation stays disabled, not blocked by rights.
    expect(evaluateButton()).toBeDisabled();
  });
});
