import { render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import type * as SyncApi from "./sync-api";
import { useObjectConflictHref } from "./useObjectConflictHref";

const getObjectConflictLink = vi.hoisted(() => vi.fn());
vi.mock("./sync-api", async original => ({ ...(await original<typeof SyncApi>()), getObjectConflictLink }));

const PROVIDER_ID = "92834059-c39f-4b2d-aaf2-b8494920b471";
const CONFLICT_ID = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const OBJECT_A = "12345678-1234-4234-8234-123456789012";
const OBJECT_B = "12345678-1234-4234-8234-123456789013";
const HREF = `/inventory/sync/${PROVIDER_ID}/discrepancies?conflict=${CONFLICT_ID}`;
const paired = { provider_id: PROVIDER_ID, conflict_id: CONFLICT_ID };

const permissions = (scopeKey: string): PermissionsValue => ({
  roles: [],
  isAdmin: false,
  userId: scopeKey,
  scopeKey,
  can: (action, resource) => action === "READ" && resource === "INVENTORY",
  canAny: () => false,
  hasRole: () => false,
});

function Probe({ objectId }: { objectId: string | null }) {
  const href = useObjectConflictHref("dcim.device", objectId);
  return href ? <a href={href}>Discrepancies</a> : <output aria-label="No discrepancy link" />;
}

function tree(client: QueryClient, scopeKey: string, objectId: string | null) {
  return <QueryClientProvider client={client}>
    <PermissionsContext.Provider value={permissions(scopeKey)}>
      <Probe objectId={objectId} />
    </PermissionsContext.Provider>
  </QueryClientProvider>;
}

const scopedClient = () => new QueryClient({ defaultOptions: { queries: { retry: false } } });

describe("object discrepancy link state", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    getObjectConflictLink.mockReset();
  });

  it("renders the source discrepancy address for a confirmed pair", async () => {
    getObjectConflictLink.mockResolvedValue(paired);
    render(tree(scopedClient(), "scope-a", OBJECT_A));
    expect(await screen.findByRole("link", { name: "Discrepancies" })).toHaveAttribute("href", HREF);
    expect(getObjectConflictLink).toHaveBeenCalledWith("dcim.device", OBJECT_A, expect.anything());
  });

  it("shows no link while the address check is pending", async () => {
    getObjectConflictLink.mockReturnValue(new Promise(() => {}));
    render(tree(scopedClient(), "scope-a", OBJECT_A));
    await waitFor(() => expect(getObjectConflictLink).toHaveBeenCalled());
    expect(screen.queryByRole("link", { name: "Discrepancies" })).toBeNull();
  });

  it("hides the retained link immediately when the authorization scope changes", async () => {
    const client = scopedClient();
    getObjectConflictLink.mockResolvedValue(paired);
    const view = render(tree(client, "scope-a", OBJECT_A));
    await screen.findByRole("link", { name: "Discrepancies" });

    getObjectConflictLink.mockReturnValue(new Promise(() => {}));
    view.rerender(tree(client, "scope-b", OBJECT_A));
    expect(screen.queryByRole("link", { name: "Discrepancies" })).toBeNull();
    await waitFor(() => expect(getObjectConflictLink).toHaveBeenCalledTimes(2));
    expect(screen.queryByRole("link", { name: "Discrepancies" })).toBeNull();
  });

  it("hides the retained link immediately when the object changes", async () => {
    const client = scopedClient();
    getObjectConflictLink.mockResolvedValue(paired);
    const view = render(tree(client, "scope-a", OBJECT_A));
    await screen.findByRole("link", { name: "Discrepancies" });

    getObjectConflictLink.mockReturnValue(new Promise(() => {}));
    view.rerender(tree(client, "scope-a", OBJECT_B));
    expect(screen.queryByRole("link", { name: "Discrepancies" })).toBeNull();
    await waitFor(() => expect(getObjectConflictLink).toHaveBeenLastCalledWith("dcim.device", OBJECT_B, expect.anything()));
  });

  it("does not request an address for an id that is not a UUID", () => {
    render(tree(scopedClient(), "scope-a", "device-1"));
    expect(screen.getByLabelText("No discrepancy link")).toBeInTheDocument();
    expect(getObjectConflictLink).not.toHaveBeenCalled();
  });
});
