import { normalizeInventoryOrdering, type InventoryOrdering } from "@/shared/settings/inventoryOrdering";

export function normalizeConnectionOrdering(raw: string): InventoryOrdering[] {
  try {
    const value: unknown = JSON.parse(raw);
    if (!Array.isArray(value)) return [];
    return normalizeInventoryOrdering({ contexts: { connections: value } }).contexts.connections ?? [];
  } catch {
    return [];
  }
}
