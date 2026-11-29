import { describe, expect, it } from "vitest";
import type { Capability, CurrentUser } from "@/features/auth/api";
import { buildPermissions } from "@/shared/auth/permissionsContext";
import { firstLandingPath, visibleNavigation } from "./navigation";
import { surfaceAccess } from "./access";

function permissions(capabilities: Capability[], uiCapabilities: Capability[] = [], roles: string[] = []) {
  const user: CurrentUser = { id: "reader", username: "reader", email: "reader@example.test", roles, capabilities, uiCapabilities };
  return buildPermissions(user);
}

describe("UI entry contract", () => {
  it("keeps object-filtered Inventory accessible without a global entry grant", () => {
    const reader = permissions([{ action: "READ", resourceType: "INVENTORY" }]);
    expect(surfaceAccess.inventory(reader)).toBe(true);
    expect(firstLandingPath(reader)).toBe("/inventory/resources");
  });

  it("does not expose a global directory or audit log for object-scoped availability", () => {
    const reader = permissions([
      { action: "READ", resourceType: "USER" },
      { action: "VIEW_AUDIT", resourceType: "AUDIT_EVENT" },
    ]);
    expect(surfaceAccess.directory(reader)).toBe(false);
    expect(surfaceAccess.audit(reader)).toBe(false);
    expect(visibleNavigation(reader).flatMap(section => section.items).some(item => item.path === "/audit-logs")).toBe(false);
  });

  it.each([
    ["monitoring reader", [{ action: "READ", resourceType: "MONITORING" }], "/observability"],
    ["SSO operator", [{ action: "READ", resourceType: "KEYCLOAK" }], "/access-control?tab=sso"],
    ["restore operator", [{ action: "UPDATE", resourceType: "BACKUP" }], "/administration/backup"],
    ["user directory reader", [{ action: "READ", resourceType: "USER" }], "/access-control?tab=directory"],
    ["policy reader", [{ action: "READ", resourceType: "POLICY" }], "/access-control?tab=access"],
  ] satisfies Array<[string, Capability[], string]>)("lands a %s on their permitted workspace", (_name, capabilities, path) => {
    expect(firstLandingPath(permissions(capabilities, capabilities))).toBe(path);
  });

  it("lands a job-template-only reader on jobs rather than a denied Connections page", () => {
    const reader = permissions([
      { action: "READ", resourceType: "PLAYBOOK_JOB_TEMPLATE" },
    ], [
      { action: "READ", resourceType: "PLAYBOOK_JOB_TEMPLATE" },
    ]);
    expect(firstLandingPath(reader)).toBe("/playbooks/jobs");
  });

  it("keeps onboarding available without treating it as an administrative privilege", () => {
    const reader = permissions([]);
    const destinations = visibleNavigation(reader).flatMap(section => section.items);
    expect(destinations.some(item => item.path === "/mcp")).toBe(true);
    expect(firstLandingPath(reader)).toBe("/user/settings");
  });

  it("does not infer instance administration from policy-management rights or a role name", () => {
    const policyManager = permissions([{ action: "MANAGE_POLICIES", resourceType: "POLICY" }], [], ["admin"]);
    expect(surfaceAccess.instanceSettings(policyManager)).toBe(false);
    expect(surfaceAccess.sso(policyManager)).toBe(false);
    expect(surfaceAccess.backup(policyManager)).toBe(false);
    expect(visibleNavigation(policyManager).some(section => section.labelKey === "nav.administration")).toBe(false);
  });
});
