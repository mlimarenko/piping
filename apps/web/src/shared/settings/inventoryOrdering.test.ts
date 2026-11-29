import { describe, expect, it } from "vitest";
import { normalizeInventoryOrdering, orderingForContext, promoteInventoryOrdering } from "./inventoryOrdering";

describe("inventory display ordering", () => {
  it("normalizes untrusted preferences, deduplicates fields and UUIDs, and preserves an explicit empty context", () => {
    const id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
    const value = normalizeInventoryOrdering({ contexts: {
      connections: [{ field: "role", direction: "desc", category_value_ids: [id.toUpperCase(), id, "invalid"] }, { field: "role", direction: "asc" }, { field: "name", direction: "invalid" }],
      "dcim.site": [],
      invalid: [{ field: "name", direction: "asc" }],
    } });
    expect(value).toEqual({ contexts: { connections: [{ field: "role", direction: "desc", category_value_ids: [id] }], "dcim.site": [] } });
    expect(orderingForContext(value, "dcim.site")).toEqual([]);
    expect(orderingForContext(value, "dcim.device")).toEqual([{ field: "name", direction: "asc" }]);
  });
  it("limits keys per context", () => {
    expect(normalizeInventoryOrdering({ contexts: { connections: Array.from({ length: 12 }, (_, i) => ({ field: `field${i}`, direction: "asc" })) } }).contexts.connections).toHaveLength(8);
  });
  it("promotes a header while preserving the other keys and category order", () => {
    const ordering = [
      { field: "name", direction: "asc" as const },
      { field: "role", direction: "asc" as const, category_value_ids: ["a", "b"] },
      { field: "site", direction: "desc" as const },
    ];
    expect(promoteInventoryOrdering(ordering, "role", "desc")).toEqual([
      { field: "role", direction: "desc", category_value_ids: ["a", "b"] },
      ordering[0], ordering[2],
    ]);
    expect(promoteInventoryOrdering(ordering, "status", "asc")).toEqual([
      { field: "status", direction: "asc" }, ...ordering,
    ]);
    expect(promoteInventoryOrdering(Array.from({ length: 8 }, (_, i) => ({ field: String(i), direction: "asc" as const })), "new", "asc")).toHaveLength(8);
  });
});
