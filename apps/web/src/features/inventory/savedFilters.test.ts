import { describe, expect, it } from "vitest";
import {
  dataflowContextToQueryAst,
  listUrlStateToQueryAst,
  queryAstToDataflowParams,
  queryAstToListUrlState,
} from "./savedFilters";

describe("savedFilters typed AST conversion", () => {
  it("round-trips InventoryListUrlState to typed SavedFilterQueryAst and back identically", () => {
    const ast = listUrlStateToQueryAst({
      search: "edge-01",
      page: 3,
      sort: { key: "name", dir: "desc" },
      columnFilters: { status: ["active", "staged"], site: ["msk-1"] },
    });

    expect(ast).toEqual({
      search: "edge-01",
      sort: "name",
      order: "desc",
      filters: { status: ["active", "staged"], site: ["msk-1"] },
      view: null,
    });

    const applied = queryAstToListUrlState(ast, new Set(["status", "site"]));
    expect(applied.valid).toBe(true);
    expect(applied.missingFields).toEqual([]);
    expect(applied.patch).toEqual({
      search: "edge-01",
      page: 0,
      sort: { key: "name", dir: "desc" },
      columnFilters: { status: ["active", "staged"], site: ["msk-1"] },
    });
  });

  it("rejects invalid AST tokens and flags deleted filter fields without executing them", () => {
    const invalid = queryAstToListUrlState(
      {
        search: null,
        sort: "name",
        order: "invalid_dir",
        filters: {
          "status; DROP TABLE dcim_device--": ["active"],
          deleted_cf: ["foo"],
          status: ["active"],
        },
        view: null,
      },
      new Set(["status"]),
    );

    expect(invalid.valid).toBe(false);
    expect(invalid.invalidIssues.length).toBeGreaterThanOrEqual(2);
    expect(invalid.missingFields).toEqual(["deleted_cf"]);
    expect(invalid.patch.columnFilters).toEqual({ status: ["active"] });
  });

  it("round-trips Dataflow named views through the shared saved-filter AST and flags deleted selectors", () => {
    const ast = dataflowContextToQueryAst({
      search: "billing",
      view: "topology",
      focus: "app:app-1",
      status: "active",
      application: "app-1",
      group: "grp-deleted",
      transport: "tcp",
      tag: "",
    });
    expect(ast.view).toEqual({
      mode: "topology",
      focus_id: "app:app-1",
      group_id: "grp-deleted",
      application_id: "app-1",
    });

    const restored = queryAstToDataflowParams(ast, {
      applicationIds: new Set(["app-1"]),
      groupIds: new Set(["grp-other"]),
    });
    expect(restored.valid).toBe(true);
    expect(restored.missingSelectors).toEqual(["group:grp-deleted"]);
    expect(restored.params).toMatchObject({
      q: "billing",
      view: "topology",
      focus: "app:app-1",
      status: "active",
      application: "app-1",
      group: null,
      transport: "tcp",
    });
  });
});
