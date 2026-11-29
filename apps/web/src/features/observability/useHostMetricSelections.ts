import { useContext, useMemo } from "react";
import { useQueries, type UseQueryResult } from "@tanstack/react-query";

import {
  getHostMetricSelections,
  type HostMetricSelection,
  type HostMetricSelectionsResponse,
} from "@/features/observability/api";
import { chunkHostIds, createHostBatchQueue } from "@/features/observability/hostBatch";
import { HOST_METRIC_SELECTIONS_KEY } from "@/features/observability/keys";
import { PermissionsContext } from "@/shared/auth/permissionsContext";

export interface UseHostMetricSelectionsResult {
  byHost: Map<string, HostMetricSelection>;
  isLoading: boolean;
  /** True when at least one batch failed; callers fail closed. */
  isError: boolean;
}

// Configuration changes when an operator edits monitoring setup and when a
// same-principal row policy changes without a new scopeKey. Revalidate on the
// same bounded cadence as the host-label value cache, and let every monitoring
// mutation invalidate the key explicitly.
const HOST_SELECTION_STALE_MS = 15_000;
const HOST_SELECTION_REFETCH_MS = 30_000;

// Scrolling swaps the visible batch set, so combining only the current results
// would drop the configuration of rows already on screen. Keep the last known
// selection per host for the session, bounded, and never evict the current
// window (the retained map is insertion-ordered, oldest window first).
const HOST_SELECTION_RETAIN_LIMIT = 5_000;

// Stable empty result for the missing-provider case, so consumers do not see a
// fresh Map identity on every render.
const EMPTY_HOST_SELECTIONS: Map<string, HostMetricSelection> = new Map();

// Partitioned by client authorization scope so a changed principal or
// capability grid cannot resurrect a previous scope's target names, metrics or
// source list after the new read is denied or fails.
function retainedKey(scopeKey: string, hostId: string): string {
  return `${scopeKey}\u0000${hostId}`;
}

function createHostSelectionCombiner(
  scopeKey: string,
): (results: UseQueryResult<HostMetricSelectionsResponse>[]) => UseHostMetricSelectionsResult {
  const retained = new Map<string, HostMetricSelection>();
  let snapshot = new Map<string, HostMetricSelection>();
  let snapshotDirty = false;
  return (results) => {
    let isError = false;
    for (const result of results) {
      if (result.isError) isError = true;
      for (const selection of result.data?.hosts ?? []) {
        const key = retainedKey(scopeKey, selection.host_id);
        if (retained.get(key) !== selection) {
          retained.set(key, selection);
          snapshotDirty = true;
        }
      }
    }
    while (retained.size > HOST_SELECTION_RETAIN_LIMIT) {
      const oldest = retained.keys().next().value;
      if (oldest === undefined) break;
      retained.delete(oldest);
      snapshotDirty = true;
    }
    if (snapshotDirty) {
      snapshot = new Map(Array.from(retained.values(), (selection) => [selection.host_id, selection]));
      snapshotDirty = false;
    }
    return { byHost: snapshot, isLoading: results.some((result) => result.isLoading), isError };
  };
}

/**
 * Effective monitoring configuration for the rendered and inspected hosts. A failed batch
 * sets `isError` instead of silently reporting "not configured", so callers can
 * fail closed and hide monitoring rather than claim the host is unmonitored.
 */
export function useHostMetricSelections(targetIds: string[], inspectedHostId?: string): UseHostMetricSelectionsResult {
  // No provider means no authoritative authorization scope. Disable the reads
  // and report the fail-closed error rather than fetching into a shared
  // fallback namespace.
  const scopeKey = useContext(PermissionsContext)?.scopeKey ?? null;
  const batches = useMemo(() => chunkHostIds(targetIds, inspectedHostId), [inspectedHostId, targetIds]);
  const request = useMemo(() => createHostBatchQueue(getHostMetricSelections), []);
  const combine = useMemo(() => createHostSelectionCombiner(scopeKey ?? ""), [scopeKey]);
  const result = useQueries({
    queries: batches.map((batch) => ({
      queryKey: [...HOST_METRIC_SELECTIONS_KEY, scopeKey ?? "", batch] as const,
      queryFn: ({ signal }: { signal: AbortSignal }) => request(batch, signal),
      enabled: scopeKey !== null,
      refetchInterval: HOST_SELECTION_REFETCH_MS,
      refetchIntervalInBackground: false,
      staleTime: HOST_SELECTION_STALE_MS,
      // A denied or failed configuration read must hide monitoring at once.
      // Retrying turns a 401/403 into a request storm and delays fail-closed.
      retry: false,
    })),
    combine,
  });
  if (scopeKey === null) return { byHost: EMPTY_HOST_SELECTIONS, isLoading: false, isError: true };
  return result;
}
