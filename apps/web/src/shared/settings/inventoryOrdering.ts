import type { OrderingKey } from "@/shared/api/ordering";

export type InventoryOrdering = OrderingKey;
export interface InventoryOrderingPreference {
  contexts: Record<string, InventoryOrdering[]>;
}

export const INVENTORY_ORDERING_SETTING = "inventory.display.ordering";
export const DEFAULT_INVENTORY_ORDERING: InventoryOrdering[] = [{ field: "name", direction: "asc" }];
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function normalizeInventoryOrdering(value: unknown): InventoryOrderingPreference {
  const contexts: InventoryOrderingPreference["contexts"] = {};
  if (!record(value) || !record(value.contexts)) return { contexts };
  for (const [context, raw] of Object.entries(value.contexts).slice(0, 100)) {
    if (!/^(connections|[a-z][a-z0-9_]*\.[a-z][a-z0-9_]*)$/.test(context) || context.length > 128 || !Array.isArray(raw)) continue;
    const seen = new Set<string>();
    const ordering: InventoryOrdering[] = [];
    for (const item of raw) {
      if (ordering.length === 8) break;
      if (!record(item) || typeof item.field !== "string" || !item.field || item.field.length > 128 || seen.has(item.field) || (item.direction !== "asc" && item.direction !== "desc")) continue;
      seen.add(item.field);
      const ids = Array.isArray(item.category_value_ids)
        ? [...new Set(item.category_value_ids.filter((id): id is string => typeof id === "string" && uuid.test(id)).map((id) => id.toLowerCase()))].slice(0, 100)
        : [];
      ordering.push({ field: item.field, direction: item.direction, ...(ids.length ? { category_value_ids: ids } : {}) });
    }
    contexts[context] = ordering;
  }
  return { contexts };
}

export function orderingForContext(preference: InventoryOrderingPreference, context: string): InventoryOrdering[] {
  return preference.contexts[context] ?? DEFAULT_INVENTORY_ORDERING;
}

/** Promote a table header to the leading key without losing the remaining keys. */
export function promoteInventoryOrdering(
  ordering: readonly InventoryOrdering[],
  field: string,
  direction: InventoryOrdering["direction"],
): InventoryOrdering[] {
  const existing = ordering.find((entry) => entry.field === field);
  return [{ ...existing, field, direction }, ...ordering.filter((entry) => entry.field !== field)].slice(0, 8);
}
