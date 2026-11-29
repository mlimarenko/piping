import { COVERAGE_KEY, TARGET_RULES_KEY } from "./keys";

/**
 * TanStack Query keys of the target-rule UI.
 *
 * Every key is rooted in the shared `TARGET_RULES_KEY` prefix so the
 * monitoring invalidator clears rules, previews and detail reads together, and
 * the coverage read stays under the coverage owner's prefix.
 */
export const TARGET_RULE_PREVIEW_KEY = [...TARGET_RULES_KEY, "preview"] as const;

export function targetRuleListKey(limit: number, offset: number) {
  return [...TARGET_RULES_KEY, "list", { limit, offset }] as const;
}

export function targetRuleDetailKey(id: string) {
  return [...TARGET_RULES_KEY, "detail", id] as const;
}

/** Rule coverage rows derived from one fleet coverage read. */
export const TARGET_RULE_COVERAGE_KEY = [...COVERAGE_KEY, "target-rules"] as const;

export function targetRuleInventoryOptionKey(entity: string, search: string) {
  return [...TARGET_RULES_KEY, "inventory-options", entity, search] as const;
}

export function targetRuleInventoryValueKey(field: string, id: string) {
  return [...TARGET_RULES_KEY, "inventory-value", field, id] as const;
}
