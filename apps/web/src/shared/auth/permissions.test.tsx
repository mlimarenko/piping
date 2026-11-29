import { screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { render } from "@/test/pageChrome";
import "@/shared/i18n";
import PageChrome from "@/shared/ui-shared/PageChrome";
import type { Capability, CurrentUser } from "@/features/auth/api";
import { RequireCapability } from "./permissions";
import { buildPermissions, PermissionsContext, type PermissionsValue } from "./permissionsContext";

const permissions = (allowed: boolean): PermissionsValue => ({
  roles: [], isAdmin: false, can: () => allowed, canAny: () => allowed, hasRole: () => false,
  userId: null, scopeKey: `test:allowed:${allowed}`,
});

describe("guarded route chrome", () => {
  it("replaces page actions with an explicit denied title when access is removed", () => {
    const page = (allowed: boolean) => <PermissionsContext.Provider value={permissions(allowed)}>
      <RequireCapability check={value => value.can("READ", "INVENTORY")}>
        <PageChrome title="Resources" actions={<button>Create resource</button>} />
        <div>Resource content</div>
      </RequireCapability>
    </PermissionsContext.Provider>;
    const view = render(page(true));
    expect(within(screen.getByRole("banner")).getByRole("heading", { level: 1 })).toHaveTextContent("Resources");
    expect(screen.getByRole("button", { name: "Create resource" })).toBeInTheDocument();
    view.rerender(page(false));
    expect(within(screen.getByRole("banner")).getByRole("heading", { level: 1 })).not.toHaveTextContent("Resources");
    expect(screen.queryByRole("button", { name: "Create resource" })).toBeNull();
    expect(screen.queryByText("Resource content")).toBeNull();
    expect(screen.queryByRole("status")).toBeNull();
    view.rerender(page(true));
    expect(within(screen.getByRole("banner")).getByRole("heading", { level: 1 })).toHaveTextContent("Resources");
    expect(screen.getByRole("button", { name: "Create resource" })).toBeInTheDocument();
  });
});

const user = (capabilities: Capability[]): CurrentUser => ({
  id: "shared-principal",
  username: "shared",
  email: "shared@example.test",
  roles: ["viewer"],
  capabilities,
});

const READ_INVENTORY: Capability = { action: "READ", resourceType: "INVENTORY" };
const READ_USER: Capability = { action: "READ", resourceType: "USER" };

describe("authorization scope identity", () => {
  it("changes when only capabilities change and is stable for identical input", () => {
    const full = buildPermissions(user([READ_INVENTORY, READ_USER]));
    const revoked = buildPermissions(user([READ_INVENTORY]));
    expect(full.userId).toBe("shared-principal");
    expect(revoked.userId).toBe(full.userId);
    expect(revoked.roles).toEqual(full.roles);
    expect(revoked.isAdmin).toBe(full.isAdmin);
    expect(revoked.can("READ", "USER")).toBe(false);
    expect(full.can("READ", "USER")).toBe(true);
    expect(revoked.scopeKey).not.toBe(full.scopeKey);
    expect(buildPermissions(user([READ_USER, READ_INVENTORY])).scopeKey).toBe(full.scopeKey);
    expect(buildPermissions(user([READ_INVENTORY])).scopeKey).toBe(revoked.scopeKey);
  });
});
