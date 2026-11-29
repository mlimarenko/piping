import type { components } from "@/shared/api/schema.gen";

/**
 * Frozen boundary between the GlobalSearch surface and the app-level
 * destination composition.
 *
 * `SearchResult.destination` is semantic (`kind`, `entity`, `section`,
 * `focus`). Only the app composition knows every feature's canonical route
 * owner, so the dialog asks it for an href and never builds one itself.
 */
export type GlobalSearchResult = components["schemas"]["SearchResult"];

export interface SearchDestinationContext {
  pathname: string;
  /** Current location search, including the leading `?`; empty when absent. */
  search: string;
  /** Current location hash, including the leading `#`; empty when absent. */
  hash: string;
}

export type ResolveSearchDestination = (
  result: GlobalSearchResult,
  context: SearchDestinationContext,
) => string | null;

/**
 * App composition: canonical `record_type` token -> existing i18n label key.
 *
 * The search feature never owns a record-kind vocabulary; the composition next
 * to the destination table maps the published token to the label registry that
 * already renders that entity.
 */
export type RecordKindLabelKeys = Readonly<Record<string, string>>;

/**
 * Canonical inventory type options and their field loader live in the shared
 * owner so the search feature and the inventory matrix do not declare the same
 * contract twice.
 */
export type {
  InventoryFieldsLoader,
  InventorySearchTypeOption,
} from "@/shared/api/searchTypes";
