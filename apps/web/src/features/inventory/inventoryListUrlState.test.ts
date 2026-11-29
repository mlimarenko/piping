import { describe, expect, it } from "vitest";
import {
  parseInventoryListUrlState,
  writeInventoryListUrlState,
} from "./inventoryListUrlState";

describe("inventoryListUrlState", () => {
  it("round-trips search, page, sort, and multi-value column filters while preserving entity/ordering params", () => {
    const base = new URLSearchParams("entity=Devices&ordering=%5B%5D");
    const updated = writeInventoryListUrlState(base, {
      search: "edge-1",
      page: 2,
      sort: { key: "name", dir: "desc" },
      columnFilters: { status: ["active", "planned"], site: ["site-1"] },
    });

    expect(updated.get("entity")).toBe("Devices");
    expect(updated.get("ordering")).toBe("[]");
    expect(parseInventoryListUrlState(updated)).toEqual({
      search: "edge-1",
      page: 2,
      sort: { key: "name", dir: "desc" },
      columnFilters: { status: ["active", "planned"], site: ["site-1"] },
    });
  });

  it("ignores invalid page/order values and strips empty defaults when writing", () => {
    const parsed = parseInventoryListUrlState(
      new URLSearchParams("page=-3&sort=name&order=sideways&f.status="),
    );
    expect(parsed).toEqual({
      search: "",
      page: 0,
      sort: null,
      columnFilters: {},
    });

    const cleared = writeInventoryListUrlState(
      new URLSearchParams("entity=Virtual+Machines&q=web&page=3&sort=name&order=asc&f.status=active"),
      { search: "", page: 0, sort: null, columnFilters: {} },
    );
    expect(cleared.toString()).toBe("entity=Virtual+Machines");
  });
});
