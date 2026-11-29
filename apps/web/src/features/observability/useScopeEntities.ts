import { useMemo } from "react";
import { useQueries, useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { listAllResources } from "@/features/inventory/api";
import {
  inventoryRelationKey,
  useInventoryRelations,
  type InventoryRelationRef,
} from "@/features/inventory/relationLabels";
import { inventoryResourceOption } from "@/features/inventory/resourceOptions";
import { CONNECTION_TARGETS_QUERY_KEY, listConnectionTargets } from "@/features/connections/api";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import {
  MONITORING_SCOPE_ENTITY,
  MONITORING_TARGET_SCOPES,
  scopeTargetLabel,
  type EagerMonitoringScope,
  type MonitoringScopeType,
} from "./scope";

interface ScopeOption {
  id: string;
  name: string;
}

export interface ScopeEntities {
  /** Options keyed by scope layer, for the target picker. */
  optionsByScope: Record<Exclude<MonitoringScopeType, "global">, ScopeOption[]>;
  /** Resolve a `scope_type` + `scope_id` to a display name. */
  resolveName: (type: string, id: string | null | undefined) => string;
  isPending: boolean;
}

interface UseScopeEntitiesOptions {
  enabled?: boolean;
  includeConnectionTargets?: boolean;
  /**
   * IP addresses referenced by the caller's current rows and detail. Only these
   * ids are read, one bounded detail per distinct id; the IP catalogue is never
   * downloaded.
   */
  ipAddressIds?: readonly string[];
}

type DictionaryScope = EagerMonitoringScope;

/**
 * Loads complete monitoring scope dictionaries (sites, tenants, roles) so list
 * rows can resolve `scope_id` → name without leaking raw UUIDs.
 *
 * Connection targets are intentionally not loaded by default: large installs can
 * have tens of thousands of targets, so those pickers use server-side search.
 * IP addresses are the same: an IP-scoped assignment is resolved from the
 * referenced inventory record through the canonical selected-reference cache
 * (only the ids the caller currently shows, one detail read per distinct id),
 * never by downloading the IP catalogue.
 * Shared by all assignment panels (exporter / query-source / metric-set).
 */
export function useScopeEntities(
  globalLabel: string,
  options: UseScopeEntitiesOptions = {},
): ScopeEntities {
  const { enabled = true, includeConnectionTargets = false, ipAddressIds } = options;
  const { t } = useTranslation();
  const { can } = usePermissions();
  const canReadTargets = can("READ", "CONNECTION_TARGET");
  // Site/tenant/role dictionaries are Inventory reads: without it no dictionary
  // request is made and no cached label survives a revocation.
  const canReadInventory = can("READ", "INVENTORY");
  const dictionariesReadable = enabled && canReadInventory;
  const targets = useQuery({
    queryKey: CONNECTION_TARGETS_QUERY_KEY,
    queryFn: () => listConnectionTargets(),
    enabled: enabled && includeConnectionTargets && canReadTargets,
    staleTime: 60_000,
    retry: false,
  });
  const queryScopes = useMemo(
    () =>
      MONITORING_TARGET_SCOPES.filter(
        (scope): scope is DictionaryScope =>
          scope !== "connection_target" && scope !== "ip_address",
      ),
    [],
  );

  const queries = useQueries({
    queries: queryScopes.map((scope) => ({
      queryKey: ["observability", "scope-entity", MONITORING_SCOPE_ENTITY[scope]],
      queryFn: () => listAllResources(MONITORING_SCOPE_ENTITY[scope]),
      staleTime: 60_000,
      enabled: dictionariesReadable,
    })),
  });

  // Only the ids the caller currently shows become refs; the relation cache
  // deduplicates equal ids and reads nothing until one is referenced.
  const ipRefs = useMemo(() => {
    const seen = new Set<string>();
    const refs: InventoryRelationRef[] = [];
    for (const id of ipAddressIds ?? []) {
      if (!id || seen.has(id)) continue;
      seen.add(id);
      refs.push({ entity: "IP Addresses", id });
    }
    return refs;
  }, [ipAddressIds]);
  const ipResources = useInventoryRelations(ipRefs, enabled && canReadInventory);

  const optionsByScope = useMemo(() => {
    const map = {} as Record<Exclude<MonitoringScopeType, "global">, ScopeOption[]>;
    MONITORING_TARGET_SCOPES.forEach((scope) => {
      // IP addresses and connection targets resolve outside the dictionaries.
      const index = scope === "site" || scope === "tenant" || scope === "role"
        ? queryScopes.indexOf(scope)
        : -1;
      const rows = index >= 0 ? queries[index] : undefined;
      // A permission refusal (no READ INVENTORY, or a 403 reported by the
      // server) yields no options at all — including rows still cached from a
      // session that had the permission. Other failures are equally masked.
      const denied = rows?.error instanceof ApiError && rows.error.status === 403;
      const readable = dictionariesReadable && !rows?.isError && !denied;
      map[scope] = index >= 0 && readable ? (rows?.data ?? []).map((r) => ({ id: r.id, name: r.name })) : [];
    });
    return map;
  }, [queries, queryScopes, dictionariesReadable]);

  const names = useMemo(() => {
    const map = new Map<string, string>();
    for (const [scope, rows] of Object.entries(optionsByScope)) {
      for (const row of rows) map.set(`${scope}:${row.id}`, row.name);
    }
    // Never expose stale cached names after READ visibility has been removed.
    if (includeConnectionTargets && canReadTargets && !targets.isError) {
      for (const row of targets.data?.items ?? []) {
        map.set(`connection_target:${row.id}`, [row.name, row.targetKind, row.primaryIp].filter(Boolean).join(" · "));
      }
    }
    // A referenced IP resolves through the canonical reference cache with the
    // shared Resource label/VRF projection. A denied, forbidden or deleted
    // record stays unnamed so the caller keeps its explicit fallback.
    if (canReadInventory) {
      for (const ref of ipRefs) {
        const resource = ipResources.get(inventoryRelationKey(ref.entity, ref.id));
        if (!resource) continue;
        map.set(`ip_address:${ref.id}`, scopeTargetLabel(inventoryResourceOption("IP Addresses", resource)));
      }
    }
    return map;
  }, [
    optionsByScope,
    includeConnectionTargets,
    canReadTargets,
    targets.data,
    targets.isError,
    canReadInventory,
    ipRefs,
    ipResources,
  ]);

  const resolveName = useMemo(
    () => (type: string, id: string | null | undefined): string => {
      if (type === "global") return globalLabel;
      if (!id) return "";
      const match = names.get(`${type}:${id}`);
      if (match) return match;
      return t("observability.workflow.nameUnavailable");
    },
    [globalLabel, names, t],
  );

  return {
    optionsByScope,
    resolveName,
    // A disabled dictionary query stays idle forever; it must not hold the
    // caller in a loading state.
    isPending: dictionariesReadable && queries.some((q) => q.isPending),
  };
}
