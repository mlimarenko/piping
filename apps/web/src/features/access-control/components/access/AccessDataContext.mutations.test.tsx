import { render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import { AccessDataProvider, useAccessData } from "./AccessDataContext";
import { AllPermissions } from "@/test/permissions";
import type * as AccessApi from "@/features/access-control/api";
import type * as InventoryApi from "@/features/inventory/api";
import { notify } from "@/shared/lib/notifications";

/* The CRUD orchestration (defineCrudMutation) lives inside AccessDataProvider,
   which no existing test exercises directly: the component tests mock
   `useAccessData`. This test drives the real provider so the shared mutation
   wiring — call the API, invalidate the owning collection, toast success — is
   pinned to behaviour rather than to source text. */

const apiMock = vi.hoisted(() => ({
  createGroup: vi.fn(),
  listAllUsers: vi.fn(),
  listAllGroups: vi.fn(),
  listAllRoles: vi.fn(),
  listPolicies: vi.fn(),
  listGrants: vi.fn(),
  getAccessVocabulary: vi.fn(),
}));

vi.mock("@/features/access-control/api", async (importOriginal) => ({
  ...(await importOriginal<typeof AccessApi>()),
  ...apiMock,
}));

vi.mock("@/features/inventory/api", async (importOriginal) => ({
  ...(await importOriginal<typeof InventoryApi>()),
  listResources: vi.fn().mockResolvedValue({ items: [], total: 0 }),
}));

vi.mock("@/shared/lib/notifications", () => ({
  notify: vi.fn(),
}));

function Probe() {
  const { createGroup } = useAccessData();
  return <button onClick={() => createGroup({ name: "SRE", externalId: "" })}>add</button>;
}

/** Reports the mapped Inventory capabilities and whether the vocabulary's
 *  resource map has resolved, so a mapping test can tell "empty because not
 *  advertised" apart from "empty because not loaded yet". */
function InventoryProbe() {
  const { inventoryTypes, constraintAttributeKeys } = useAccessData();
  return (
    <>
      <span data-testid="resource-key-count">{Object.keys(constraintAttributeKeys).length}</span>
      <span data-testid="inventory-types">
        {inventoryTypes
          .map(
            (type) =>
              `${type.objectType}|${type.typedActions.join(",")}|${type.constraintAttributeKeys.join(",")}|${type.typedScoping ? "typed" : "coarse"}`,
          )
          .join(";")}
      </span>
    </>
  );
}

function renderProvider(children: ReactNode = <Probe />) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <AccessDataProvider>{children}</AccessDataProvider>
      </AllPermissions>
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  apiMock.listAllUsers.mockResolvedValue([]);
  apiMock.listAllGroups.mockResolvedValue([]);
  apiMock.listAllRoles.mockResolvedValue([]);
  apiMock.listPolicies.mockResolvedValue({ items: [], total: 0 });
  apiMock.listGrants.mockResolvedValue({ items: [], total: 0 });
  apiMock.getAccessVocabulary.mockResolvedValue({ resources: [], actions: [], inventory_types: [] });
  apiMock.createGroup.mockResolvedValue({ id: "g1", name: "SRE", externalId: "" });
});

describe("AccessDataProvider CRUD orchestration", () => {
  it("calls the API, invalidates the owning collection, and toasts success on create", async () => {
    renderProvider();
    screen.getByRole("button", { name: "add" }).click();

    await waitFor(() => expect(apiMock.createGroup).toHaveBeenCalledWith({ name: "SRE", externalId: "" }));

    // Success toast uses the per-resource message key (resolved through i18n).
    await waitFor(() => expect(vi.mocked(notify)).toHaveBeenCalledWith("success", expect.stringContaining("created")));

    // Invalidation re-fetches the full groups collection (initial load + refresh).
    await waitFor(() => expect(apiMock.listAllGroups).toHaveBeenCalledTimes(2));
  });

  it("maps the vocabulary's inventory types verbatim", async () => {
    apiMock.getAccessVocabulary.mockResolvedValue({
      actions: [],
      resources: [],
      inventory_types: [
        {
          object_type: "dcim.tag",
          actions: ["READ", "UPDATE"],
          typed_scoping: true,
          typed_scoping_actions: ["READ", "UPDATE"],
          constraint_attribute_keys: ["object_type", "tenant_id"],
        },
        {
          object_type: "ipam.prefix",
          actions: ["READ"],
          typed_scoping: false,
          typed_scoping_actions: [],
          constraint_attribute_keys: [],
        },
      ],
    });
    renderProvider(<InventoryProbe />);

    await waitFor(() =>
      expect(screen.getByTestId("inventory-types")).toHaveTextContent(
        "dcim.tag|READ,UPDATE|object_type,tenant_id|typed;ipam.prefix|||coarse",
      ),
    );
  });

  it("advertises no inventory capabilities when the vocabulary omits them", async () => {
    apiMock.getAccessVocabulary.mockResolvedValue({
      actions: [],
      resources: [
        {
          resource_type: "INVENTORY",
          status: "enforced",
          pat_grantable_actions: [],
          constraint_attribute_keys: ["object_type"],
        },
      ],
    });
    renderProvider(<InventoryProbe />);

    // Wait until the vocabulary itself resolved, then assert it advertised none.
    await waitFor(() => expect(screen.getByTestId("resource-key-count")).toHaveTextContent("1"));
    expect(screen.getByTestId("inventory-types")).toHaveTextContent(/^$/);
  });
});
