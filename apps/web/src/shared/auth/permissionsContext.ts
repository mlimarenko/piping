import { createContext, useContext } from "react";
import type { AccessAction, AccessResourceType, Capability, CurrentUser } from "@/features/auth/api";

export type CapabilityScope = "any" | "entry";
export type CapabilityCheck = (permissions: PermissionsValue) => boolean;

/**
 * Client-side authorization, seeded from `/auth/me` (`CurrentUser.capabilities`,
 * `CurrentUser.uiCapabilities` and `roles`). The single primitive the SPA uses
 * to gate navigation, routes, and controls. This is an affordance layer, not a
 * client-side policy evaluator: the server re-checks every request, including
 * the target object and payload.
 *
 * Capabilities are type-level: `can("UPDATE", "INVENTORY")` means "may update
 * some inventory object", not authority over a specific id. Per-object decisions
 * stay server-side. Non-filtered collections and fixed instance pages use
 * scope "entry", whose decisions come from the same backend guards as the API.
 * Missing entry metadata denies; an any-object grant is never its fallback.
 *
 * Non-component exports live here (separate from the `.tsx` components) so the
 * provider file satisfies `react-refresh/only-export-components`.
 */
export interface PermissionsValue {
  roles: string[];
  /** Policy-management availability, not authority over unrelated instance functions. */
  isAdmin: boolean;
  can: (action: AccessAction, resourceType: AccessResourceType, scope?: CapabilityScope) => boolean;
  /** True if ANY of the actions is allowed on the resource type. */
  canAny: (resourceType: AccessResourceType, actions: AccessAction[], scope?: CapabilityScope) => boolean;
  hasRole: (role: string) => boolean;
  /** Identity of the authenticated principal this value was built for.
   *  `null` means "no authenticated identity". */
  userId: string | null;
  /** Revision of the current client authorization scope: the principal id, the
   *  type-level UI capability grid, the roles and the admin flag. It changes
   *  when `/auth/me` delivers a different principal or a different capability
   *  grid, so consumers can key caches and requests on it instead of copying a
   *  role list. It describes the client UI contract only: the server remains the
   *  per-object authority. */
  scopeKey: string;
}

/**
 * Deterministic scope revision. Two callers that differ in identity, in any
 * capability of the type-level UI grid, in their roles or in the admin flag get
 * different keys; identical authorization input yields an identical key
 * regardless of object identity.
 */
function scopeKeyOf(
  userId: string | null,
  capabilities: readonly string[],
  roles: readonly string[],
  isAdmin: boolean,
): string {
  return JSON.stringify([
    userId,
    [...new Set(capabilities)].sort(),
    [...roles].sort(),
    isAdmin,
  ]);
}

export const PermissionsContext = createContext<PermissionsValue | null>(null);

export function buildPermissions(user: CurrentUser | undefined): PermissionsValue {
  const roles = user?.roles ?? [];
  const userId = user?.id ?? null;
  const capabilities = (user?.capabilities ?? []).map((c) => `${c.action}:${c.resourceType}`);
  const grid = new Set(capabilities);
  const entries = new Set((user?.uiCapabilities ?? []).map((c) => `${c.action}:${c.resourceType}`));
  const can = (action: AccessAction, resourceType: AccessResourceType, scope: CapabilityScope = "any") =>
    (scope === "entry" ? entries : grid).has(`${action}:${resourceType}`);
  // A real admin can manage the policy engine itself. Derive from capability,
  // not the role name, so renamed/custom admin roles still resolve correctly.
  const isAdmin = can("MANAGE_POLICIES", "POLICY");
  return {
    roles,
    userId,
    scopeKey: scopeKeyOf(userId, capabilities, roles, isAdmin),
    can,
    canAny: (resourceType, actions, scope) => actions.some((a) => can(a, resourceType, scope)),
    hasRole: (role) => roles.includes(role),
    isAdmin,
  };
}

export function requiresCapability(
  action: AccessAction,
  resourceType: AccessResourceType,
  scope: CapabilityScope = "any",
): CapabilityCheck {
  return permissions => permissions.can(action, resourceType, scope);
}

export function requiresAnyCapability(
  capabilities: readonly Capability[],
  scope: CapabilityScope = "any",
): CapabilityCheck {
  return permissions => capabilities.some(({ action, resourceType }) => permissions.can(action, resourceType, scope));
}

export const usePermissions = (): PermissionsValue => {
  const ctx = useContext(PermissionsContext);
  if (!ctx) throw new Error("usePermissions must be used within a PermissionsProvider");
  return ctx;
};
