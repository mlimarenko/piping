/**
 * Canonical Custom Fields catalog route, tab vocabulary and tab href params.
 *
 * The page's tab switcher and the GlobalSearch destination table both read this
 * module, so a search hit can never name a tab the page does not render, and
 * the page never restates the route string. The record seed parameter
 * (`?search=`) stays owned by `shared/hooks/useSearchSeed`.
 */

/** Route of the Custom Fields catalog page, gated by `READ INVENTORY`. */
export const CUSTOM_FIELDS_ROUTE = "/inventory/custom-fields";

/** Query parameter naming the active catalog tab. */
export const CUSTOM_FIELDS_TAB_PARAM = "tab";

/** The definition catalog tab; the page's default surface. */
export const CUSTOM_FIELDS_TAB_DEFINITIONS = "definitions";

/** The choice-set catalog tab. */
export const CUSTOM_FIELDS_TAB_CHOICE_SETS = "choice-sets";

/** Catalog tabs in render order; each one renders its own server list. */
export const CUSTOM_FIELDS_TABS = [
  CUSTOM_FIELDS_TAB_DEFINITIONS,
  CUSTOM_FIELDS_TAB_CHOICE_SETS,
] as const;

export type CustomFieldsTab = (typeof CUSTOM_FIELDS_TABS)[number];

/** Tab shown when the URL names none or an unknown one. */
export const DEFAULT_CUSTOM_FIELDS_TAB: CustomFieldsTab = CUSTOM_FIELDS_TAB_DEFINITIONS;

/** Resolves `?tab=`; an unknown name stays unresolved instead of guessing. */
export function parseCustomFieldsTab(
  value: string | null | undefined,
): CustomFieldsTab | undefined {
  return CUSTOM_FIELDS_TABS.find((tab) => tab === value);
}

/** Route params that select one tab, for the search destination table. */
export function customFieldsTabParams(
  tab: CustomFieldsTab,
): Readonly<Record<string, string>> {
  return { [CUSTOM_FIELDS_TAB_PARAM]: tab };
}
