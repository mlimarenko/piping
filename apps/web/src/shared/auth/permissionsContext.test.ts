import { describe, expect, it } from "vitest";
import type { CurrentUser } from "@/features/auth/api";
import { buildPermissions, requiresAnyCapability, requiresCapability } from "./permissionsContext";

const user = (overrides: Partial<CurrentUser> = {}): CurrentUser => ({
  id: "reader", username: "reader", email: "reader@example.test",
  roles: [], capabilities: [], uiCapabilities: [], ...overrides,
});

describe("capability scope", () => {
  it("does not turn an object grant into a collection entry decision", () => {
    const permissions = buildPermissions(user({ capabilities: [{ action: "READ", resourceType: "USER" }] }));
    expect(permissions.can("READ", "USER")).toBe(true);
    expect(permissions.can("READ", "USER", "entry")).toBe(false);
    expect(requiresCapability("READ", "USER", "entry")(permissions)).toBe(false);
  });

  it("uses the server entry decision for the exact action and resource", () => {
    const permissions = buildPermissions(user({
      capabilities: [
        { action: "READ", resourceType: "USER" },
        { action: "UPDATE", resourceType: "KEYCLOAK" },
      ],
      uiCapabilities: [{ action: "READ", resourceType: "USER" }],
    }));
    expect(permissions.can("READ", "USER", "entry")).toBe(true);
    expect(permissions.can("UPDATE", "USER", "entry")).toBe(false);
    expect(permissions.can("UPDATE", "KEYCLOAK", "entry")).toBe(false);
    expect(permissions.canAny("KEYCLOAK", ["READ", "UPDATE"], "entry")).toBe(false);
  });

  it("fails closed when entry metadata or the current principal is missing", () => {
    const permissions = buildPermissions(user({ uiCapabilities: undefined, capabilities: [{ action: "READ", resourceType: "BACKUP" }] }));
    expect(permissions.can("READ", "BACKUP")).toBe(true);
    expect(permissions.can("READ", "BACKUP", "entry")).toBe(false);
    expect(buildPermissions(undefined).can("READ", "BACKUP", "entry")).toBe(false);
  });

  it("does not interpret role names as permissions", () => {
    const permissions = buildPermissions(user({ roles: ["admin", "instance-administrator"] }));
    expect(permissions.can("UPDATE", "SETTINGS", "entry")).toBe(false);
    expect(permissions.can("CREATE", "INVENTORY")).toBe(false);
  });

  it("shares the same scope-aware primitive for alternative entry requirements", () => {
    const check = requiresAnyCapability([
      { action: "READ", resourceType: "BACKUP" },
      { action: "UPDATE", resourceType: "BACKUP" },
    ], "entry");
    expect(check(buildPermissions(user({ uiCapabilities: [{ action: "UPDATE", resourceType: "BACKUP" }] })))).toBe(true);
    expect(check(buildPermissions(user({ capabilities: [{ action: "UPDATE", resourceType: "BACKUP" }] })))).toBe(false);
  });
});
