import type { InventoryEntityKey } from "@/shared/api/types";
import { MONITORING_SCOPE_TYPES, type MonitoringScopeType } from "./api";

export { MONITORING_SCOPE_TYPES };
export type { MonitoringScopeType };

/** Scope layers that resolve a concrete `scope_id` against an inventory entity. */
export const MONITORING_TARGET_SCOPES = MONITORING_SCOPE_TYPES.filter(
  (scope): scope is Exclude<MonitoringScopeType, "global"> => scope !== "global",
);

/**
 * Scope layers whose target picker loads a complete dictionary. Large
 * catalogues (connection targets, IP addresses) stay out of this map and use
 * server-side search instead.
 */
export type EagerMonitoringScope = "site" | "tenant" | "role";

/**
 * Maps dictionary-backed monitoring scopes to the entity their `scope_id`
 * points at. `global` carries no target, `connection_target` resolves through
 * the connection target workspace, and `ip_address` resolves one selected
 * inventory record through its own server-side reference picker.
 */
export const MONITORING_SCOPE_ENTITY: Record<EagerMonitoringScope, InventoryEntityKey> = {
  site: "Sites",
  tenant: "Tenants",
  role: "Device Roles",
};

/** i18n key suffix for each scope label, under `observability.scope.*`. */
export const MONITORING_SCOPE_I18N_KEY: Record<MonitoringScopeType, string> = {
  global: "global",
  site: "site",
  tenant: "tenant",
  role: "role",
  connection_target: "connection_target",
  ip_address: "ip_address",
};

/**
 * One display label from a target option's name and the subtitle that
 * distinguishes equal names (a VRF, site, kind). Shared by the scope pickers
 * and the row/label resolvers so both render the same identity.
 */
export const scopeTargetLabel = (target: { name: string; subtitle?: string | null }): string =>
  [target.name, target.subtitle].filter(Boolean).join(" · ");

/** A scope row as stored on monitoring assignments. */
export interface ScopedRow {
  scope_type: string;
  scope_id?: string | null;
}

/**
 * IP addresses referenced by the caller's current rows. The shared scope
 * dictionaries read only these ids (one bounded detail per distinct id) and
 * never download the IP catalogue.
 */
export const ipScopeIds = (rows: readonly ScopedRow[]): string[] =>
  rows
    .filter((row) => row.scope_type === "ip_address")
    .map((row) => row.scope_id)
    .filter((id): id is string => Boolean(id));

/** Human-readable default labels (used as i18n `defaultValue` fallbacks). */
export const MONITORING_SCOPE_LABEL: Record<MonitoringScopeType, string> = {
  global: "Global",
  site: "Site",
  tenant: "Tenant",
  role: "Role",
  connection_target: "Connection target",
  ip_address: "IP address",
};
