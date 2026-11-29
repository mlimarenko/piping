import { useMemo } from "react";
import { useQuery } from "@tanstack/react-query";
import { listAllProfiles, type MonitoringProfile } from "./api";
import { PROFILES_KEY } from "./keys";

export interface MonitoringProfileOption {
  id: string;
  name: string;
  slug: string;
}

export interface MonitoringProfileOptions {
  profiles: MonitoringProfileOption[];
  byId: Map<string, MonitoringProfileOption>;
  isPending: boolean;
  isError: boolean;
}

/**
 * Readable monitoring profile options for the rule editor, list and detail.
 *
 * The profiles owner already paginates to completion through the native
 * `collectAllPages` helper (`listAllProfiles`), so callers get real names and
 * ids without an unbounded inventory read. A failed read leaves the map empty;
 * selected ids keep rendering as ids instead of disappearing.
 */
export function useMonitoringProfileOptions(enabled = true): MonitoringProfileOptions {
  const query = useQuery({
    queryKey: PROFILES_KEY,
    queryFn: () => listAllProfiles(),
    enabled,
    staleTime: 60_000,
  });
  const profiles = useMemo(
    () =>
      (query.data ?? []).map((profile: MonitoringProfile) => ({
        id: profile.id,
        name: profile.name,
        slug: profile.slug,
      })),
    [query.data],
  );
  const byId = useMemo(() => new Map(profiles.map((profile) => [profile.id, profile])), [profiles]);
  return { profiles, byId, isPending: query.isPending, isError: query.isError };
}
