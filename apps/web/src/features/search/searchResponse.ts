import type { components } from "@/shared/api/schema.gen";
import { isInventorySearchMatch, isObjectRef } from "@/shared/api/searchHit";

/**
 * Defensive parser for `GET /api/v1/search`.
 *
 * The dialog renders exactly the generated `SearchResponse` contract. A
 * malformed envelope, an unknown category status, a non-inventory identity
 * without its required shape or an `unavailable` category carrying rows is an
 * invalid payload: the caller shows its error state and never reinterprets it
 * as an empty successful search.
 */

export type SearchResponse = components["schemas"]["SearchResponse"];
export type SearchCategoryResult = components["schemas"]["SearchCategoryResult"];
export type SearchResult = components["schemas"]["SearchResult"];
export type SearchCategory = components["schemas"]["SearchCategory"];

const CATEGORY_TOKENS: readonly SearchCategory[] = ["inventory", "access", "integrations", "automation", "monitoring", "navigation"];
const DESTINATION_KINDS = ["inventory_resource", "section", "page"];

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function optionalString(value: unknown): boolean {
  return value == null || typeof value === "string";
}

function isDestination(value: unknown): boolean {
  return record(value) && DESTINATION_KINDS.includes(String(value.kind)) &&
    optionalString(value.entity) && optionalString(value.section) && optionalString(value.focus);
}

function isIdentity(value: unknown): boolean {
  if (!record(value)) return false;
  if (value.kind === "inventory") {
    return isObjectRef(value.object) && Array.isArray(value.path) && value.path.every(isObjectRef) &&
      (value.connection_target_id == null || typeof value.connection_target_id === "string");
  }
  if (value.kind === "record") {
    return typeof value.record_type === "string" && value.record_type !== "" &&
      typeof value.record_id === "string" && value.record_id !== "" &&
      typeof value.label === "string";
  }
  return false;
}

function isResult(value: unknown, category: SearchCategory): value is SearchResult {
  return record(value) && value.category === category && isIdentity(value.identity) && isDestination(value.destination) &&
    Array.isArray(value.matches) && value.matches.length <= 4 && value.matches.every(isInventorySearchMatch);
}

function isCategoryResult(value: unknown): value is SearchCategoryResult {
  if (!record(value) || !CATEGORY_TOKENS.includes(value.category as SearchCategory)) return false;
  const category = value.category as SearchCategory;
  if (value.status !== "ok" && value.status !== "unavailable") return false;
  if (typeof value.total !== "number" || !Number.isSafeInteger(value.total) || value.total < 0) return false;
  if (!Array.isArray(value.items)) return false;
  if (value.status === "unavailable") return value.items.length === 0;
  return value.total >= value.items.length && value.items.every((item) => isResult(item, category));
}

export function parseSearchResponse(value: unknown): SearchResponse | null {
  if (!record(value) || !Array.isArray(value.categories)) return null;
  if (typeof value.limit !== "number" || !Number.isSafeInteger(value.limit) || value.limit < 1) return null;
  if (typeof value.offset !== "number" || !Number.isSafeInteger(value.offset) || value.offset < 0) return null;

  const seen = new Set<SearchCategory>();
  const categories: SearchCategoryResult[] = [];
  for (const raw of value.categories) {
    if (!isCategoryResult(raw) || seen.has(raw.category)) return null;
    seen.add(raw.category);
    categories.push(raw);
  }
  return { categories, limit: value.limit, offset: value.offset };
}
