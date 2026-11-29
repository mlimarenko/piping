import { Key, Award, UserCheck, Users, type LucideIcon } from "lucide-react";

import { surfaceAccess } from "@/app/access";
import { requiresCapability, type CapabilityCheck, type PermissionsValue } from "@/shared/auth/permissionsContext";

/**
 * Canonical access-control destinations and section vocabulary.
 *
 * `AccessControlWorkspace` (the `?tab=` shell) and `AccessDirectory` (the
 * `?section=` strip) both read this module, and the GlobalSearch metadata
 * projects the same list, so a section id, its label and the capability that
 * renders it are declared once.
 */

export const ACCESS_CONTROL_ROUTE = "/access-control";

/** Shell tab selected by `?tab=`; anything else falls back to Access Rules. */
export const ACCESS_CONTROL_TABS = ["access", "directory", "sso"] as const;
export type AccessControlTab = (typeof ACCESS_CONTROL_TABS)[number];

export function accessControlTab(value: string | null | undefined): AccessControlTab | undefined {
  return ACCESS_CONTROL_TABS.find((tab) => tab === value);
}

export type AccessDirectorySection = "users" | "groups" | "roles" | "grants";

export interface AccessDirectorySectionDefinition {
  id: AccessDirectorySection;
  labelKey: string;
  icon: LucideIcon;
  /** Collection gate: the page hides a section whose capability is missing. */
  gate: CapabilityCheck;
}

/** Directory sections in strip order, each rendering one collection. */
export const ACCESS_DIRECTORY_SECTIONS: readonly AccessDirectorySectionDefinition[] = [
  {
    id: "users",
    labelKey: "accessControl.tabs.users",
    icon: Users,
    gate: requiresCapability("READ", "USER", "entry"),
  },
  {
    id: "groups",
    labelKey: "accessControl.tabs.groups",
    icon: UserCheck,
    gate: requiresCapability("READ", "GROUP", "entry"),
  },
  {
    id: "roles",
    labelKey: "accessControl.tabs.roles",
    icon: Key,
    gate: requiresCapability("READ", "ROLE", "entry"),
  },
  {
    id: "grants",
    labelKey: "accessControl.tabs.grants",
    icon: Award,
    gate: requiresCapability("READ", "ROLE", "entry"),
  },
];

/** Resolves `?section=`; an unknown name stays unresolved instead of guessing. */
export function accessDirectorySection(
  value: string | null | undefined,
): AccessDirectorySectionDefinition | undefined {
  return ACCESS_DIRECTORY_SECTIONS.find((section) => section.id === value);
}

/** Absolute href of one directory section; the shell keeps its own tab list. */
export function accessDirectorySectionHref(section: AccessDirectorySection): string {
  const params = new URLSearchParams({ tab: "directory", section });
  return `${ACCESS_CONTROL_ROUTE}?${params.toString()}`;
}

/** Sections a caller may read — the one visibility decision page and search share. */
export function visibleAccessDirectorySections(
  permissions: PermissionsValue,
): AccessDirectorySectionDefinition[] {
  return ACCESS_DIRECTORY_SECTIONS.filter((section) => section.gate(permissions));
}

/**
 * Shell visibility of the whole workspace tab: the directory needs any of its
 * collection capabilities, while Access Rules and SSO keep their own surface
 * gate from `surfaceAccess`.
 */
export function visibleAccessControlTabs(permissions: PermissionsValue): AccessControlTab[] {
  return ACCESS_CONTROL_TABS.filter((tab) =>
    tab === "access"
      ? surfaceAccess.accessRules(permissions)
      : tab === "sso"
        ? surfaceAccess.sso(permissions)
        : visibleAccessDirectorySections(permissions).length > 0,
  );
}
