import { buildDataTableFilterParams, type DataTableFilterParamConfig } from "@/shared/ui-shared/tableState";

/**
 * Sort/filter metadata for the audit-log {@link DataTable}.
 *
 * The shared table owns the sort/filter UX (header-click cycle + the
 * `ColumnFilterMenu` funnel popover). This module is the single consumer
 * contract: it maps each rendered column `key` to the backend sort key and
 * declares which columns feed the exact backend query dimension. Actor, action,
 * target type and outcome are the `IN` dimensions; the timestamp range and the
 * named target selection are edited in the same column funnels but are not
 * value-list dimensions, so they stay feature state.
 *
 * The audit columns render under UI-friendly keys (`timestamp`, `actor`,
 * `action`, `target`), so each is mapped to its backend sort key here.
 */

export type AuditFilterDimension = "actorIds" | "eventTypes" | "targetTypes" | "outcomes";
type AuditBackendFilterParam = "actor_id" | "event_type" | "target_type" | "outcome";

interface AuditTableConfig {
  sortKeys: string[];
  sortKeyByColumn: Record<string, string>;
  filterColumns: DataTableFilterParamConfig[];
  filterDimensionByColumn: Record<string, AuditFilterDimension>;
}

export const AUDIT_TABLE_CONFIG: AuditTableConfig = {
  sortKeys: ["timestamp", "actor", "action", "target", "outcome"],
  sortKeyByColumn: {
    timestamp: "created_at",
    actor: "actor",
    action: "event_type",
    target: "target_type",
    outcome: "outcome",
  },
  filterColumns: [
    { colKey: "actor", param: "actor_id" },
    { colKey: "action", param: "event_type" },
    { colKey: "target", param: "target_type" },
    { colKey: "outcome", param: "outcome" },
  ],
  filterDimensionByColumn: {
    actor: "actorIds",
    action: "eventTypes",
    target: "targetTypes",
    outcome: "outcomes",
  },
};

export const AUDIT_FILTER_DIMENSION_BY_COLUMN = AUDIT_TABLE_CONFIG.filterDimensionByColumn;

/** Column keys that get a sort affordance (every other column opts out). */
export const AUDIT_SORTABLE_COLUMN_KEYS = new Set(AUDIT_TABLE_CONFIG.sortKeys);

export function auditSortParamForColumn(columnKey: string | null | undefined): string | undefined {
  if (!columnKey) return undefined;
  return AUDIT_TABLE_CONFIG.sortKeyByColumn[columnKey];
}

export function buildAuditFilterParams(
  columnFilters: Record<string, string[]>,
): Partial<Record<AuditFilterDimension, string[]>> {
  const backendParams = buildDataTableFilterParams(
    columnFilters,
    AUDIT_TABLE_CONFIG.filterColumns,
  ) as Partial<Record<AuditBackendFilterParam, string[]>>;

  return {
    ...(backendParams.actor_id ? { actorIds: backendParams.actor_id } : {}),
    ...(backendParams.event_type ? { eventTypes: backendParams.event_type } : {}),
    ...(backendParams.target_type ? { targetTypes: backendParams.target_type } : {}),
    ...(backendParams.outcome ? { outcomes: backendParams.outcome } : {}),
  };
}
