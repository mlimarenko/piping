import { useEffect, useRef } from "react";
import { useSearchParams } from "react-router";

/**
 * Query parameter that carries a GlobalSearch `focus` into a list surface.
 *
 * The destination composition (`@/app/search/destinations`) writes it; the
 * list owner consumes it through {@link useSearchSeed}. It is the only seed
 * parameter lists read, and each list keeps its remaining state local.
 */
export const SEARCH_SEED_PARAM = "search";

/**
 * Applies the canonical `?search=` seed to a list's local filter state.
 *
 * The list's own search input stays local and debounced: the URL is read, never
 * written, so the other query parameters (`tab`, `section`, …) are preserved
 * untouched and typing does not rewrite the address bar. The seed is applied on
 * the first render and again whenever the parameter changes, which is exactly
 * what a GlobalSearch navigation produces.
 */
export function useSearchSeed(apply: (term: string) => void): void {
  const [params] = useSearchParams();
  const seed = params.get(SEARCH_SEED_PARAM) ?? "";

  const applyRef = useRef(apply);
  useEffect(() => {
    applyRef.current = apply;
  });

  const appliedRef = useRef<string | null>(null);
  useEffect(() => {
    if (appliedRef.current === seed) return;
    appliedRef.current = seed;
    applyRef.current(seed);
  }, [seed]);
}
