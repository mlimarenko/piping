import { DATAFLOW_ENDPOINTS } from "./dataflowEndpoints";
import { inventoryResourceDetailHref, isInventoryEntityKey } from "./resourceLinks";
import { inventoryResourceDisplayName } from "./resourceOptions";
import { useInventoryResourceRow } from "./useInventoryResourceRow";
import type { DataflowEndpointResponse } from "./dataflows-api";

/** Concrete single-object endpoints; scopes and groups resolve to many objects. */
const CONCRETE_ENDPOINT_TYPES: ReadonlySet<DataflowEndpointResponse["object_type"]> = new Set([
  "dcim.device",
  "virtualization.virtualmachine",
  "ipam.service",
  "ipam.ipaddress",
]);

export type EndpointDetailLink =
  | { status: "aggregate"; href: null; name: null }
  | { status: "unavailable"; href: null; name: null }
  | { status: "pending"; href: null; name: null }
  | { status: "ready"; href: string; name: string };

/**
 * Persisted detail link for one concrete graph endpoint.
 *
 * It reuses the shared `useInventoryResourceRow` owner: a link (and the name it
 * carries) exists only after the current scoped detail read confirmed the exact
 * row. Pending, denied, deleted and payload-identity mismatches all resolve to
 * the same no-name unavailable state, so a retained cache entry or a previous
 * scope cannot author a link. Aggregates have no single persisted record.
 */
export function useDataflowEndpointDetailLink(
  endpoint: DataflowEndpointResponse,
  returnTo: string,
  enabled = true,
): EndpointDetailLink {
  const supported = CONCRETE_ENDPOINT_TYPES.has(endpoint.object_type);
  const entity = supported ? DATAFLOW_ENDPOINTS[endpoint.object_type].entity : null;
  const id = supported ? endpoint.object_id ?? null : null;
  const row = useInventoryResourceRow(entity, id, enabled);
  if (!supported) return { status: "aggregate", href: null, name: null };
  if (!isInventoryEntityKey(entity) || !id || !row.readable) return { status: "unavailable", href: null, name: null };
  if (row.isPending) return { status: "pending", href: null, name: null };
  if (row.isError || !row.data || !row.idMatches) return { status: "unavailable", href: null, name: null };
  const href = inventoryResourceDetailHref(entity, row.data.resource.id, returnTo);
  if (!href) return { status: "unavailable", href: null, name: null };
  return { status: "ready", href, name: inventoryResourceDisplayName(row.data.resource) };
}
