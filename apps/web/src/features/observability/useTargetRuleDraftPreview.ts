import { useQuery } from "@tanstack/react-query";
import type { ApiError } from "@/shared/api/client";
import { useDebouncedValue } from "@/shared/hooks/useDebouncedValue";
import { previewTargetRule, type TargetRulePreview } from "./api";
import {
  TARGET_RULE_PREVIEW_HOST_LIMIT,
  invalidTargetRuleUuidValues,
  targetRuleDraftBody,
  targetRuleDraftKey,
  type TargetRuleDraftValues,
} from "./targetRuleMatch";
import { TARGET_RULE_PREVIEW_KEY } from "./targetRuleQueries";

const PREVIEW_DEBOUNCE_MS = 350;

/**
 * - `incomplete`: the draft cannot be previewed yet (no profile or a
 *   non-canonical identity); nothing was requested.
 * - `pending`: the current draft is being previewed; the previous preview is
 *   no longer authoritative.
 * - `stale`: the draft changed after the last preview; the numbers on screen
 *   would describe an older draft, so none are published.
 * - `ready`: the response belongs to the exact current draft.
 * - `error`: the request for the current draft failed; the draft itself stays.
 */
export type TargetRulePreviewStatus = "incomplete" | "pending" | "stale" | "ready" | "error";

export interface TargetRuleDraftPreview {
  status: TargetRulePreviewStatus;
  /** Identity of the current draft (predicate + enabled + ordered profiles). */
  draftKey: string;
  /** Preview of the current draft only; never a response for an older one. */
  preview: TargetRulePreview | null;
  /** Draft identity the published preview belongs to, or null. */
  previewKey: string | null;
  error: ApiError | null;
  refetch: () => void;
}

interface UseTargetRuleDraftPreviewOptions {
  /** False while the caller cannot or must not preview (no read permission). */
  enabled: boolean;
  /** Bumped to force a fresh evaluation of an unchanged draft. */
  epoch?: number;
}

/**
 * Live preview of the canonical draft, requested BEFORE any save.
 *
 * The query key is the draft identity, so a response can only ever populate the
 * entry of the draft that produced it: a late answer for an older draft lands
 * in a different cache entry, cannot render as the current one and cannot
 * authorise a save or a zero-match confirmation. The key is debounced and
 * React Query aborts the in-flight request when the key changes, so typing does
 * not queue requests for every intermediate predicate.
 */
export function useTargetRuleDraftPreview(
  values: TargetRuleDraftValues,
  options: UseTargetRuleDraftPreviewOptions,
): TargetRuleDraftPreview {
  const draftKey = targetRuleDraftKey(values);
  const debouncedValues = useDebouncedValue(values, PREVIEW_DEBOUNCE_MS);
  const debouncedKey = targetRuleDraftKey(debouncedValues);
  const settled = debouncedKey === draftKey;
  const incomplete =
    values.profile_ids.length === 0 || invalidTargetRuleUuidValues(values.match).length > 0;
  const query = useQuery<TargetRulePreview, ApiError>({
    queryKey: [...TARGET_RULE_PREVIEW_KEY, debouncedKey, options.epoch ?? 0],
    queryFn: ({ signal }) =>
      previewTargetRule(
        targetRuleDraftBody(debouncedValues),
        { limit: TARGET_RULE_PREVIEW_HOST_LIMIT, offset: 0 },
        signal,
      ),
    enabled: options.enabled && !incomplete && settled,
    retry: false,
    staleTime: 0,
  });

  const authoritative = settled && !incomplete && query.isSuccess;
  const status: TargetRulePreviewStatus = incomplete
    ? "incomplete"
    : !settled
      ? query.data !== undefined
        ? "stale"
        : "pending"
      : query.isError
        ? "error"
        : query.isPending || query.isFetching
          ? "pending"
          : "ready";

  return {
    status,
    draftKey,
    preview: authoritative ? (query.data ?? null) : null,
    previewKey: authoritative ? debouncedKey : null,
    error: query.error ?? null,
    refetch: () => {
      if (settled && !incomplete && options.enabled) void query.refetch();
    },
  };
}
