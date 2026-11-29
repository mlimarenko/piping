import { useMemo } from "react";
import { useQueries, useQuery } from "@tanstack/react-query";
import { getResource, listResources } from "@/features/inventory/api";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import type { Resource } from "@/shared/api/types";
import {
  TARGET_RULE_FIELD_ENTITY,
  TARGET_RULE_INVENTORY_PAGE_SIZE,
  TARGET_RULE_NAME_LOOKUP_LIMIT,
  TARGET_RULE_UUID_FIELDS,
  type TargetRuleMatchDraft,
  type TargetRuleMatchField,
  type TargetRuleUuidField,
} from "./targetRuleMatch";
import {
  targetRuleInventoryOptionKey,
  targetRuleInventoryValueKey,
} from "./targetRuleQueries";

export interface TargetRuleInventoryOption {
  id: string;
  label: string;
  searchText: string;
}

export interface TargetRuleInventoryOptions {
  items: TargetRuleInventoryOption[];
  /** Server total for the current search; larger than `items` means "narrow it". */
  total: number;
  isPending: boolean;
  isError: boolean;
  /** False when the caller may not read inventory: no request was made, or the
   *  server denied the read (403). */
  canRead: boolean;
}

/**
 * Bounded, server-searched options of one inventory matcher vocabulary.
 *
 * One page of `listResources` is requested only while the picker is open, so a
 * large catalogue is never loaded into memory. The page size and the honest
 * server `total` are published to the caller, which tells the operator to
 * narrow the search instead of pretending the list is complete.
 *
 * A caller without READ INVENTORY, or one the server answers 403, gets no
 * options and no total — cached rows from a broader past are not republished —
 * and a closed or unauthorized picker is not reported as loading forever.
 */
export function useTargetRuleInventoryOptions(
  field: TargetRuleUuidField,
  options: { search: string; enabled: boolean },
): TargetRuleInventoryOptions {
  const { can } = usePermissions();
  const canReadInventory = can("READ", "INVENTORY");
  const entity = TARGET_RULE_FIELD_ENTITY[field];
  const search = options.search.trim();
  const query = useQuery({
    queryKey: targetRuleInventoryOptionKey(entity, search),
    queryFn: () =>
      listResources(entity, {
        search: search || undefined,
        limit: TARGET_RULE_INVENTORY_PAGE_SIZE,
        offset: 0,
      }),
    enabled: options.enabled && canReadInventory,
    staleTime: 60_000,
    retry: false,
  });

  const denied = query.error instanceof ApiError && query.error.status === 403;
  const authorized = canReadInventory && !denied;

  const items = useMemo(
    () =>
      authorized
        ? (query.data?.items ?? []).map((row: Resource) => ({
            id: row.id,
            label: row.name || row.id,
            searchText: row.id,
          }))
        : [],
    [authorized, query.data],
  );

  return {
    items,
    total: authorized ? query.data?.total ?? 0 : 0,
    isPending: authorized && options.enabled && query.isPending,
    isError: authorized && query.isError,
    canRead: authorized,
  };
}

export interface TargetRuleInventoryNameRequest {
  field: TargetRuleUuidField;
  ids: string[];
}

/** The UUID values of a match, grouped per field for name resolution. */
export function targetRuleInventoryNameRequests(
  match: TargetRuleMatchDraft,
): TargetRuleInventoryNameRequest[] {
  return TARGET_RULE_UUID_FIELDS.filter((field) => match[field].length > 0).map((field) => ({
    field,
    ids: match[field],
  }));
}

export interface TargetRuleInventoryNames {
  /** Real inventory name, or undefined when unreadable/unknown. */
  resolve: (field: TargetRuleMatchField, id: string) => string | undefined;
  denied: boolean;
}

/**
 * Display names of already-chosen inventory values.
 *
 * Resolution is bounded by the selection, not by the catalogue: each distinct
 * selected id gets one canonical detail read, capped at
 * {@link TARGET_RULE_NAME_LOOKUP_LIMIT}. Without READ INVENTORY no request is
 * made and every caller keeps showing the stored id — never an empty option
 * list that looks like "nothing exists".
 */
export function useTargetRuleInventoryNames(
  requests: TargetRuleInventoryNameRequest[],
): TargetRuleInventoryNames {
  const { can } = usePermissions();
  const canRead = can("READ", "INVENTORY");
  const signature = JSON.stringify(requests);
  const entries = useMemo(() => {
    const unique: { field: TargetRuleUuidField; id: string }[] = [];
    for (const request of JSON.parse(signature) as TargetRuleInventoryNameRequest[]) {
      for (const id of new Set(request.ids)) {
        unique.push({ field: request.field, id });
        if (unique.length >= TARGET_RULE_NAME_LOOKUP_LIMIT) return unique;
      }
    }
    return unique;
  }, [signature]);

  const queries = useQueries({
    queries: entries.map(({ field, id }) => ({
      queryKey: targetRuleInventoryValueKey(field, id),
      queryFn: () => getResource(TARGET_RULE_FIELD_ENTITY[field], id),
      enabled: canRead,
      staleTime: 60_000,
      retry: false,
    })),
  });

  const names = useMemo(() => {
    const map = new Map<string, string>();
    entries.forEach((entry, index) => {
      // A 403 keeps the stored id: a cached name from a session that could read
      // the record must not be republished after the server denied the read.
      const result = queries[index];
      if (result?.error instanceof ApiError && result.error.status === 403) return;
      const name = result?.data?.name;
      if (name) map.set(`${entry.field}:${entry.id}`, name);
    });
    return map;
  }, [entries, queries]);

  return {
    resolve: (field, id) => names.get(`${field}:${id}`),
    denied: !canRead,
  };
}
