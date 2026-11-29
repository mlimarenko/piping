import type { TFunction } from "i18next";
import { Layers, Plug } from "lucide-react";
import { matchPath, type Location } from "react-router";
import { SEARCH_SEED_PARAM } from "@/shared/hooks/useSearchSeed";
import type { SectionLinkItem } from "@/shared/ui-shared/SectionLinks";
import { SYNC_MAPPINGS_ROUTE } from "./syncMappingRoutes";

export { SYNC_MAPPINGS_ROUTE };

/** The single canonical query-param name for a selected provider on the providers list. */
export const SYNC_PROVIDER_PARAM = "provider";
export const SYNC_RUN_PAGE_PARAM = "runPage";
export const SYNC_CONFLICT_PARAM = "conflict";

/** The canonical sync index: the provider list, the section hub of this feature. */
export const SYNC_PROVIDERS_ROUTE = "/inventory/sync";

const SYNC_SOURCE_ROOT = `${SYNC_PROVIDERS_ROUTE}/:providerId`;
const SOURCE_SECTIONS = {
  overview: { segment: "", labelKey: "inventory.sync.sourceDetail.overview" },
  rules: { segment: "/mappings", labelKey: "inventory.sync.sourceDetail.rules" },
  runs: { segment: "/runs", labelKey: "inventory.sync.sourceDetail.runs" },
  discrepancies: { segment: "/discrepancies", labelKey: "inventory.sync.sourceDetail.discrepancies" },
} as const;

export type SyncSourceSection = keyof typeof SOURCE_SECTIONS;
export const SYNC_SOURCE_SECTIONS = (Object.keys(SOURCE_SECTIONS) as SyncSourceSection[]).map((value) => ({
  value,
  path: `${SYNC_SOURCE_ROOT}${SOURCE_SECTIONS[value].segment}`,
  labelKey: SOURCE_SECTIONS[value].labelKey,
}));
export const SYNC_SOURCE_RUN_ROUTE = `${SYNC_SOURCE_ROOT}${SOURCE_SECTIONS.runs.segment}/:runId`;

type UrlContext = Pick<Location, "search" | "hash">;
type SourceUrlContext = UrlContext & Pick<Location, "pathname">;

export function isSyncId(value: string): boolean {
  return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value);
}

export function syncProviderQueryKey(providerId: string, scopeKey: string) {
  return ["sync", "provider", providerId, scopeKey] as const;
}

function sourceDetailContext(providerId: string, location?: SourceUrlContext): string {
  const search = new URLSearchParams(location?.search);
  search.delete(SYNC_PROVIDER_PARAM);
  if (location && search.has(SYNC_RUN_PAGE_PARAM)) {
    const origin = matchPath({ path: SYNC_SOURCE_ROOT, end: false }, location.pathname)?.params.providerId;
    if (origin?.toLowerCase() !== providerId.toLowerCase()) search.delete(SYNC_RUN_PAGE_PARAM);
  }
  const qs = search.toString();
  return `${qs ? `?${qs}` : ""}${location?.hash ?? ""}`;
}

export function syncSourceDetailHref(
  providerId: string,
  section: SyncSourceSection = "overview",
  location?: SourceUrlContext,
): string {
  return `${SYNC_PROVIDERS_ROUTE}/${encodeURIComponent(providerId)}${SOURCE_SECTIONS[section].segment}${sourceDetailContext(providerId, location)}`;
}

export function syncSourceRunHref(providerId: string, runId: string, location?: SourceUrlContext): string {
  return `${syncSourceDetailHref(providerId, "runs")}/${encodeURIComponent(runId)}${sourceDetailContext(providerId, location)}`;
}

export function syncConflictHref(providerId: string, conflictId: string): string {
  return `${syncSourceDetailHref(providerId, "discrepancies")}?${new URLSearchParams({ [SYNC_CONFLICT_PARAM]: conflictId })}`;
}

export function syncSourceListHref(providerId: string | null, location: UrlContext): string {
  const params = new URLSearchParams(location.search);
  params.delete(SYNC_RUN_PAGE_PARAM);
  const { pathname, search, hash } = syncProviderNavigation({
    pathname: SYNC_PROVIDERS_ROUTE, search: params.toString(), hash: location.hash,
  }, providerId);
  return `${pathname}${search}${hash}`;
}

/** Canonical read-only detail route of one pull schedule. */
export const SYNC_PULL_SCHEDULES_ROUTE = "/inventory/sync/pull-schedules";

export function syncPullScheduleHref(id: string): string {
  return `${SYNC_PULL_SCHEDULES_ROUTE}/${encodeURIComponent(id)}`;
}

const SECTIONS = [
  { value: "providers", pathname: SYNC_PROVIDERS_ROUTE, icon: Plug, labelKey: "inventory.sync.providersTab" },
  { value: "mappings", pathname: SYNC_MAPPINGS_ROUTE, icon: Layers, labelKey: "inventory.sync.mappingsTab" },
] as const;

/**
 * Canonical sync sections: the provider list and the mapping list. The section
 * strip renders this list and the GlobalSearch metadata projects it, so an id,
 * its route and its label key have one owner.
 */
export const SYNC_SECTIONS = SECTIONS;

export type SyncSection = (typeof SYNC_SECTIONS)[number]["value"];

/**
 * Canonical providers-list href selecting `providerId` and seeding the name
 * filter. `provider` is the selection the list resolves by id; `search` is the
 * list's own name filter, so a search hit still narrows the visible rows.
 */
export function syncProvidersHref(providerId: string | null, searchTerm?: string): string {
  const query = new URLSearchParams();
  if (providerId) query.set(SYNC_PROVIDER_PARAM, providerId);
  const term = searchTerm?.trim();
  if (term) query.set(SEARCH_SEED_PARAM, term);
  const search = query.toString();
  return search ? `${SYNC_PROVIDERS_ROUTE}?${search}` : SYNC_PROVIDERS_ROUTE;
}

/**
 * Navigation target that selects (or clears) `providerId` on the current list
 * URL while preserving every other query param, the hash and the pathname.
 * Used by the three provider-selection writers (row click, create-success,
 * clear) so no one drops context/hash — only the `provider` param changes.
 */
export function syncProviderNavigation(
  location: Pick<Location, "pathname" | "search" | "hash">,
  providerId: string | null,
): { pathname: string; search: string; hash: string } {
  const next = new URLSearchParams(location.search);
  if (providerId !== null) next.set(SYNC_PROVIDER_PARAM, providerId);
  else next.delete(SYNC_PROVIDER_PARAM);
  const qs = next.toString();
  return { pathname: location.pathname, search: qs ? `?${qs}` : "", hash: location.hash };
}

/**
 * Section links with a provider-aware destination: a selected provider is
 * carried as `?provider=<id>` on the providers list and as the `:providerId`
 * path segment on the provider-scoped mappings list, so a round-trip through
 * the other section preserves the selection (and reload/back keep the inspector).
 * Other query/hash context is preserved verbatim; only the `provider` param
 * moves between query and path.
 */
export function syncSectionLinks(
  t: TFunction,
  counts: Partial<Record<SyncSection, number>>,
  location: Pick<Location, "pathname" | "search" | "hash">,
  active: SyncSection,
  providerId?: string,
): SectionLinkItem<SyncSection>[] {
  return SECTIONS.map(({ value, pathname, icon, labelKey }) => {
    let to: { pathname: string; search: string; hash: string };
    if (value === active) {
      // The active section is a no-op link to the current URL.
      to = { pathname: location.pathname, search: location.search, hash: location.hash };
    } else if (value === "providers") {
      const search = new URLSearchParams(location.search);
      if (providerId) search.set(SYNC_PROVIDER_PARAM, providerId);
      const qs = search.toString();
      to = { pathname, search: qs ? `?${qs}` : "", hash: location.hash };
    } else {
      const search = new URLSearchParams(location.search);
      search.delete(SYNC_PROVIDER_PARAM);
      const qs = search.toString();
      to = {
        pathname: providerId ? syncSourceDetailHref(providerId, "rules") : pathname,
        search: qs ? `?${qs}` : "",
        hash: location.hash,
      };
    }
    return {
      value,
      to,
      icon,
      label: counts[value] == null ? t(labelKey) : `${t(labelKey)} (${counts[value]})`,
    };
  });
}
