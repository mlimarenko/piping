import type { Location } from "react-router";

/**
 * Canonical route owner for one mapping-configuration version.
 *
 * A version is addressed by the backend's `MappingRef` wire id
 * `<logical_uuid>:<version>`. The mapping list, the editor and the global
 * search resolver all build their URLs here, so the `readonly`/`edit` segment
 * and the reference format have one definition.
 */
export const SYNC_MAPPINGS_ROUTE = "/inventory/sync/mappings";

export type SyncMappingMode = "readonly" | "edit";

const MAPPING_REF_PATTERN =
  /^([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}):(\d+)$/i;

/** Match the backend's UUID and positive i32 wire format before comparing versions. */
export function canonicalSyncMappingRef(value: string): string | undefined {
  const match = MAPPING_REF_PATTERN.exec(value);
  if (!match) return undefined;
  const version = Number(match[2]);
  const logicalId = match[1];
  if (!logicalId || !Number.isInteger(version) || version < 1 || version > 2_147_483_647) return undefined;
  return `${logicalId.toLowerCase()}:${version}`;
}

/** Absolute URL of one mapping version. `ref` must be a canonical `MappingRef`. */
export function syncMappingHref(ref: string, mode: SyncMappingMode): string {
  return `${SYNC_MAPPINGS_ROUTE}/${ref}/${mode}`;
}

/** Same URL as a `navigate` target, preserving the surrounding query and hash. */
export function syncMappingNavigation(
  location: Pick<Location, "search" | "hash">,
  ref: string,
  mode: SyncMappingMode,
): { pathname: string; search: string; hash: string } {
  return {
    pathname: syncMappingHref(ref, mode),
    search: location.search,
    hash: location.hash,
  };
}
