import { useContext, useLayoutEffect, useRef } from "react";
import { hashKey, useQuery } from "@tanstack/react-query";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import type { InventoryEntityKey } from "@/shared/api/types";
import { getResourceWithRaw, type ResourceWithRaw } from "./api";

export type InventoryResourceRow = {
  readable: boolean;
  /** The confirmed row only; retained cache never qualifies while a check runs or after a failure. */
  data: ResourceWithRaw | undefined;
  isError: boolean;
  isPending: boolean;
  errorStatus: number | undefined;
  /** True only for answers a repeated read may legitimately change (not a denial or absence). */
  retryable: boolean;
  /** The answer must belong to the requested row; a mismatched payload is not a confirmation. */
  idMatches: boolean;
  retry: () => void;
};

const normalizeId = (value: string) => value.trim().toLowerCase();

/**
 * One canonical persisted inventory detail read, shared by the PIP-421 preview
 * confirmation and the persisted destination page.
 *
 * The cache is partitioned by `PermissionsContext.scopeKey`. Every mount and
 * every key change must complete a current read before the row is exposed: the
 * query has no freshness window, retains nothing after a check fails, passes
 * the query's abort signal to `getResourceWithRaw`, and only confirms a payload
 * whose resource id matches the requested row. A retained completed entry is
 * therefore never a grant for the current scope, and a denied/absent answer
 * yields no name, member or retryable action. The server remains the row
 * authority.
 */
export function useInventoryResourceRow(
  entity: string | null | undefined,
  id: string | null | undefined,
  enabled = true,
): InventoryResourceRow {
  const permissions = useContext(PermissionsContext);
  const scopeKey = permissions?.scopeKey ?? null;
  const readable = scopeKey !== null && (permissions?.can("READ", "INVENTORY") ?? false);
  const normalizedId = id ? normalizeId(id) : null;
  const usable = readable && enabled && !!entity && !!normalizedId;
  const queryKey = ["inventory", "resources", "scoped-detail", scopeKey, entity, normalizedId] as const;
  const result = useQuery({
    queryKey,
    queryFn: ({ signal }) => {
      if (!entity || !normalizedId) throw new Error("inventory row requires an entity and id");
      return getResourceWithRaw(entity as InventoryEntityKey, normalizedId, signal);
    },
    enabled: usable,
    // A key change on an existing observer uses staleness, never a retained entry.
    staleTime: 0,
    refetchOnMount: "always",
    retry: false,
  });
  const checking = result.fetchStatus !== "idle";
  const isError = usable && result.isError && !checking;
  const isPending = usable && !isError && (result.isPending || checking || !result.isFetchedAfterMount);
  const data = usable && result.isSuccess && !isPending ? result.data : undefined;
  const errorStatus = (result.error as { status?: number } | null)?.status;
  const retryable = isError && errorStatus !== 403 && errorStatus !== 404;
  const idMatches = !!data && !!normalizedId && normalizeId(data.resource.id) === normalizedId;

  // Manual refetch bypasses `enabled`. A previous render's Retry must not
  // refetch under a different scope or row.
  const requestKey = usable ? hashKey(queryKey) : null;
  const activeRequest = useRef<string | null>(null);
  useLayoutEffect(() => {
    activeRequest.current = requestKey;
    return () => { activeRequest.current = null; };
  }, [requestKey]);
  const retry = () => {
    if (requestKey !== null && activeRequest.current === requestKey) void result.refetch({ cancelRefetch: false });
  };

  return { readable, data, isError, isPending, errorStatus, retryable, idMatches, retry };
}
