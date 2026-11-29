import { useContext, useMemo } from "react";
import { useQueries, type UseQueryResult } from "@tanstack/react-query";

import {
  getHostLabels,
  type HostLabelEntry,
  type HostLabelsResponse,
} from "@/features/observability/api";
import { chunkHostIds, createHostBatchQueue } from "@/features/observability/hostBatch";
import { PermissionsContext } from "@/shared/auth/permissionsContext";

export interface UseHostLabelsResult {
  /** host_id → cached list-label entry, for O(1) per-row lookup. */
  byHost: Map<string, HostLabelEntry>;
  isLoading: boolean;
  /** True when any returned entry is a cache miss (stale). */
  stale: boolean;
}

// Scrolling swaps the visible batch set; the queries for the previous window
// unmount, so combining only the current results blanks every row that was
// already labelled until the next batches answer. Keep the last known entry per
// host for the session instead, bounded, and never evict the current window.
const HOST_LABEL_RETAIN_LIMIT = 20_000;

// Stable empty result for the missing-provider case, so consumers do not see a
// fresh Map identity on every render.
const EMPTY_HOST_LABELS: Map<string, HostLabelEntry> = new Map();

// The retained map is partitioned by the client authorization scope: a changed
// principal or capability grid must not resurrect a previous scope's host names
// or values after the new read is denied or fails.
function retainedKey(scopeKey: string, hostId: string): string {
  return `${scopeKey}\u0000${hostId}`;
}

function createHostLabelCombiner(
  scopeKey: string,
  retainPrevious: boolean,
): (results: UseQueryResult<HostLabelsResponse>[]) => UseHostLabelsResult {
  const retained = new Map<string, HostLabelEntry>();
  let snapshot = new Map<string, HostLabelEntry>();
  let snapshotDirty = false;
  return (results) => {
    // A status-only view must not keep asserting reachability when its read fails.
    const entries = retainPrevious ? retained : new Map<string, HostLabelEntry>();
    let stale = false;
    for (const result of results) {
      if (!retainPrevious && result.isError) continue;
      for (const entry of result.data?.hosts ?? []) {
        const key = retainedKey(scopeKey, entry.host_id);
        if (entries.get(key) !== entry) {
          entries.set(key, entry);
          if (snapshot.get(entry.host_id) !== entry) snapshotDirty = true;
        }
        if (entry.stale) stale = true;
      }
    }
    while (entries.size > HOST_LABEL_RETAIN_LIMIT) {
      const oldest = entries.keys().next().value;
      if (oldest === undefined) break;
      entries.delete(oldest);
      snapshotDirty = true;
    }
    if (snapshotDirty || entries.size !== snapshot.size) {
      snapshot = new Map(Array.from(entries.values(), (entry) => [entry.host_id, entry]));
      snapshotDirty = false;
    }
    return { byHost: snapshot, isLoading: results.some((result) => result.isLoading), stale };
  };
}

/** Fetch the rendered and inspected hosts, with bounded requests and cancellable old windows. */
export function useHostLabels(
  hostIds: string[],
  { retainPrevious = true, inspectedHostId }: { retainPrevious?: boolean; inspectedHostId?: string } = {},
): UseHostLabelsResult {
  // No provider means no authoritative authorization scope. Requests stay
  // disabled instead of sharing a fallback cache namespace across principals.
  const scopeKey = useContext(PermissionsContext)?.scopeKey ?? null;
  const batches = useMemo(() => chunkHostIds(hostIds, inspectedHostId), [hostIds, inspectedHostId]);
  const request = useMemo(() => createHostBatchQueue(getHostLabels), []);
  const combine = useMemo(() => createHostLabelCombiner(scopeKey ?? "", retainPrevious), [retainPrevious, scopeKey]);
  const result = useQueries({
    queries: batches.map((batch) => ({
      queryKey: ["monitoring", "host-labels", scopeKey ?? "", batch] as const,
      queryFn: ({ signal }: { signal: AbortSignal }) => request(batch, signal),
      enabled: scopeKey !== null,
      refetchInterval: 30_000,
      refetchIntervalInBackground: false,
      refetchOnWindowFocus: true,
      staleTime: 15_000,
    })),
    combine,
  });
  if (scopeKey === null) return { byHost: EMPTY_HOST_LABELS, isLoading: false, stale: false };
  return result;
}
