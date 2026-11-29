import type { PermissionsValue } from "@/shared/auth/permissionsContext";

export const makePermissions = (can: PermissionsValue["can"]): PermissionsValue => ({
  roles: [],
  userId: null,
  scopeKey: "test:permissions",
  isAdmin: false,
  can,
  canAny: (resourceType, actions, scope) => actions.some(action => can(action, resourceType, scope)),
  hasRole: () => false,
});
