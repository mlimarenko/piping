import type { Resource } from "@/shared/api/types";

export type InventoryExportFormat = "csv" | "json";
export type InventoryExportScope = "page" | "selection" | "all_filtered";

export const MAX_INVENTORY_EXPORT_ROWS = 5000;

export interface ExportColumnDef {
  key: string;
  label: string;
  accessor: (row: Resource) => unknown;
}

const SECRET_KEY_RE = /(secret|password|passwd|token|credential|private_key|api_key|apikey)/i;
const FORMULA_PREFIX_RE = /^[\s]*[=+\-@\t\r]/;

/** Recursively strip any secret-like keys before serialization (PIP-385). */
export function stripSecretsForExport(value: unknown): unknown {
  if (value === null || value === undefined) return null;
  if (Array.isArray(value)) {
    return value.map((item) => stripSecretsForExport(item));
  }
  if (typeof value === "object") {
    const out: Record<string, unknown> = {};
    for (const [key, val] of Object.entries(value as Record<string, unknown>)) {
      if (SECRET_KEY_RE.test(key)) continue;
      out[key] = stripSecretsForExport(val);
    }
    return out;
  }
  return value;
}

/**
 * Single canonical projection for export rows: extracts only declared non-secret
 * columns plus id/name, stripping any secret-like nested keys before serialization.
 */
export function projectRowsForExport(
  rows: ReadonlyArray<Resource>,
  columns: ReadonlyArray<ExportColumnDef>,
): Array<Record<string, unknown>> {
  const safeColumns = columns.filter((col) => !SECRET_KEY_RE.test(col.key));
  return rows.map((row) => {
    const projected: Record<string, unknown> = { id: row.id };
    for (const col of safeColumns) {
      projected[col.key] = stripSecretsForExport(col.accessor(row));
    }
    return projected;
  });
}

function formatCellValue(value: unknown): string {
  if (value === null || value === undefined) return "";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") return String(value);
  return JSON.stringify(value);
}

/**
 * Neutralize spreadsheet formula injection (`=`, `+`, `-`, `@`, `\t`, `\r`,
 * including after leading whitespace) and apply RFC 4180 CSV escaping.
 */
export function encodeSafeCsvCell(value: unknown): string {
  let text = formatCellValue(value);
  if (text.length > 0 && FORMULA_PREFIX_RE.test(text)) {
    text = `'${text}`;
  }
  if (text.includes('"') || text.includes(",") || text.includes("\n") || text.includes("\r")) {
    return `"${text.replace(/"/g, '""')}"`;
  }
  return text;
}

export function encodeSafeCsv(
  projectedRows: ReadonlyArray<Record<string, unknown>>,
  columns: ReadonlyArray<ExportColumnDef>,
): string {
  const safeColumns = columns.filter((col) => !SECRET_KEY_RE.test(col.key));
  const header = ["id", ...safeColumns.map((col) => col.key)].map(encodeSafeCsvCell).join(",");
  const lines = [header];
  for (const row of projectedRows) {
    const cells = ["id", ...safeColumns.map((col) => col.key)].map((key) =>
      encodeSafeCsvCell(row[key]),
    );
    lines.push(cells.join(","));
  }
  return lines.join("\r\n");
}

export interface InventoryJsonExportEnvelope {
  entity: string;
  scope: InventoryExportScope;
  exported_count: number;
  total_matching: number;
  truncated: boolean;
  cap: number;
  items: Array<Record<string, unknown>>;
}

export function encodeExportJson(
  entity: string,
  scope: InventoryExportScope,
  projectedRows: Array<Record<string, unknown>>,
  totalMatching: number,
  cap = MAX_INVENTORY_EXPORT_ROWS,
): string {
  const truncated = totalMatching > projectedRows.length && projectedRows.length >= cap;
  const envelope: InventoryJsonExportEnvelope = {
    entity,
    scope,
    exported_count: projectedRows.length,
    total_matching: totalMatching,
    truncated,
    cap,
    items: projectedRows,
  };
  return JSON.stringify(envelope, null, 2);
}

export function safeExportFilename(entity: string, format: InventoryExportFormat): string {
  const slug = entity
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return `${slug || "inventory"}-export.${format}`;
}
