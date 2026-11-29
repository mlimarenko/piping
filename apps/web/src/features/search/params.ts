/**
 * URL contract of the single GlobalSearch dialog.
 *
 * The dialog keeps its open state, query, page offset and inventory refinement
 * in the router URL so browser back and a reload restore the same view. Every
 * key is owned by this module: writing a dialog field leaves unrelated route
 * parameters alone, and closing removes exactly these keys.
 */
export const GLOBAL_SEARCH_PARAMS = {
  open: "globalSearchOpen",
  query: "globalSearch",
  offset: "globalSearchOffset",
  type: "globalSearchType",
  field: "globalSearchField",
  operator: "globalSearchOperator",
  value: "globalSearchValue",
} as const;

export const GLOBAL_SEARCH_KEYS: readonly string[] = Object.values(GLOBAL_SEARCH_PARAMS);

/**
 * Removes the dialog's own query keys from a destination href while preserving
 * the path, the hash and every unrelated parameter. A destination that embeds
 * the current location (for example an inventory `return` link) keeps that
 * value verbatim because it is percent-encoded inside its own parameter.
 */
export function stripGlobalSearchParams(href: string): string {
  const hashIndex = href.indexOf("#");
  const hash = hashIndex >= 0 ? href.slice(hashIndex) : "";
  const withoutHash = hashIndex >= 0 ? href.slice(0, hashIndex) : href;
  const queryIndex = withoutHash.indexOf("?");
  if (queryIndex < 0) return href;
  const path = withoutHash.slice(0, queryIndex);
  const params = new URLSearchParams(withoutHash.slice(queryIndex + 1));
  for (const key of GLOBAL_SEARCH_KEYS) params.delete(key);
  const search = params.toString();
  return `${path}${search ? `?${search}` : ""}${hash}`;
}
