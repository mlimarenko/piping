import type { components } from "@/shared/api/schema.gen";

/**
 * Canonical inventory content-type token offered by the GlobalSearch type
 * filter. `token` is the exact `types=` query value (`dcim.device`), never a
 * legacy short key. The list is built by the inventory destination matrix, so
 * both the search surface and the app composition share one declaration.
 */
export interface InventorySearchTypeOption {
  /** Canonical `app_label.model` content-type token. */
  readonly token: string;
  /**
   * Existing i18n key for the human label. Resource kinds use the inventory
   * entity registry key; catalog-editor kinds use the Dataflow catalog key.
   * The surface translates it, so there is no raw-token fallback.
   */
  readonly labelKey: string;
}

/** Server-state loader for the selected inventory type's filterable fields. */
export type InventoryFieldsLoader = (
  context: string,
) => Promise<{ fields: components["schemas"]["InventoryListField"][] }>;
