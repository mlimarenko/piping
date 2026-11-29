import { describe, expect, it } from "vitest";

import {
  AUDIT_TABLE_CONFIG,
  auditSortParamForColumn,
  buildAuditFilterParams,
} from "./tableConfig";

describe("audit table config", () => {
  it("keeps audit sort and filter params declarative", () => {
    expect(AUDIT_TABLE_CONFIG.sortKeys).toEqual([
      "timestamp",
      "actor",
      "action",
      "target",
      "outcome",
    ]);
    expect(
      AUDIT_TABLE_CONFIG.filterColumns.map((column) => ({
        colKey: column.colKey,
        param: column.param,
      })),
    ).toEqual([
      { colKey: "actor", param: "actor_id" },
      { colKey: "action", param: "event_type" },
      { colKey: "target", param: "target_type" },
      { colKey: "outcome", param: "outcome" },
    ]);
    expect(auditSortParamForColumn("timestamp")).toBe("created_at");
    expect(auditSortParamForColumn("outcome")).toBe("outcome");
    expect(auditSortParamForColumn("summary")).toBeUndefined();
    expect(
      buildAuditFilterParams({
        actor: ["123e4567-e89b-12d3-a456-426614174000"],
        action: ["connection.session.created"],
        target: ["device", "site"],
        outcome: ["denied"],
      }),
    ).toEqual({
      actorIds: ["123e4567-e89b-12d3-a456-426614174000"],
      eventTypes: ["connection.session.created"],
      targetTypes: ["device", "site"],
      outcomes: ["denied"],
    });
  });
});
