import { SearchHitDetails } from "@/features/search/SearchHitDetails";
import { useMonitoringDisplayPolicy } from "@/features/observability/monitoringDisplayPolicy";
import { isInventorySearchHit } from "@/shared/api/searchHit";
import type { ConnectionTarget } from "@/shared/api/types";

/**
 * Match reasons for a connection target inside the connections workspace.
 *
 * The projection itself is owned by {@link SearchHitDetails}; this adapter only
 * fixes the workspace defaults: the tree already shows the ancestors and every
 * view shows the name, so the path and a repeated name reason are omitted and
 * only the first useful reasons are rendered. `showsAddress` says the row also
 * renders the target's own address, so that value is not repeated as a reason —
 * the visible address line is highlighted instead.
 */
export function ConnectionSearchHitDetails({ host, query = "", maxReasons = 2, showsAddress = false }: {
  host: ConnectionTarget;
  query?: string;
  maxReasons?: number;
  showsAddress?: boolean;
}) {
  const { presentation } = useMonitoringDisplayPolicy();
  if (!isInventorySearchHit(host.searchHit)) return null;
  const hit = presentation === "availability"
    ? { ...host.searchHit, matches: host.searchHit.matches.filter((match) => match.source !== "monitoring") }
    : host.searchHit;
  const visible = {
    name: host.name,
    ...(showsAddress && host.primaryIp ? { address: host.primaryIp } : {}),
  };
  return <SearchHitDetails hit={hit} title={host.name} query={query} maxReasons={maxReasons} visible={visible} showPath={false} />;
}
