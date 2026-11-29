import { useContext, useLayoutEffect, useRef } from "react";
import { hashKey, useQuery } from "@tanstack/react-query";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { dataflowEndpointInput } from "./dataflowEndpoints";
import { resolveDataflowEndpoint } from "./dataflows-api";
import type { DataflowEndpoint } from "./dataflows-api";

/**
 * Resolve one typed endpoint selector through the existing READ route.
 *
 * The cache is partitioned by the current client authorization scope: a changed
 * principal or capability grid must not show a previous scope's members, CIDRs
 * or diagnostics from a retained QueryClient. Without a provider or the
 * inventory READ capability the request stays disabled instead of sharing a
 * fallback cache namespace; `readable` tells consumers to render an explicit
 * unavailable state rather than an endless pending one. The server remains the
 * per-object authority.
 *
 * `fresh` is for an explicit operator preview: `scopeKey` covers the known
 * client capability grid only, so a server-side per-range decision can differ
 * while the scope key stays the same. Such a read checks on mount and on key
 * changes, and exposes no cached rows before the current check succeeds.
 */
export function useDataflowEndpointResolution(value: DataflowEndpoint, enabled = true, fresh = false) {
  const permissions = useContext(PermissionsContext);
  const scopeKey = permissions?.scopeKey ?? null;
  const canReadInventory = permissions?.can("READ", "INVENTORY") ?? false;
  const readable = scopeKey !== null && canReadInventory;
  const endpoint = dataflowEndpointInput(value);
  const selectorReady = value.object_type === "all" || value.object_type === "internet" || !!value.object_id;
  const selectedReady = value.address_mode !== "selected" || !!value.ipaddresses?.length;
  const canResolve = readable && enabled && selectorReady && selectedReady;
  const queryKey = ["inventory", "dataflow-resolution", scopeKey, endpoint] as const;
  const result = useQuery({
    queryKey,
    queryFn: () => resolveDataflowEndpoint(endpoint),
    enabled: canResolve,
    // Key changes on an existing observer use staleness, not refetchOnMount.
    staleTime: fresh ? 0 : 30_000,
    refetchOnMount: fresh ? "always" : undefined,
  });
  const checking = fresh && result.fetchStatus !== "idle";
  const isError = canResolve && result.isError && !checking;
  const isPending = canResolve && !isError && (result.isPending || checking || (fresh && !result.isFetchedAfterMount));
  const data = canResolve && result.isSuccess && !isPending ? result.data : undefined;

  // Manual refetch bypasses `enabled`. A previous render's Retry must not
  // refetch under a different scope, selector, or after unmount.
  const requestKey = canResolve ? hashKey(queryKey) : null;
  const activeRequest = useRef<string | null>(null);
  useLayoutEffect(() => {
    activeRequest.current = requestKey;
    return () => { activeRequest.current = null; };
  }, [requestKey]);
  const retry = () => {
    if (requestKey !== null && activeRequest.current === requestKey) void result.refetch({ cancelRefetch: false });
  };
  return { readable, data, isError, isPending, retry };
}
