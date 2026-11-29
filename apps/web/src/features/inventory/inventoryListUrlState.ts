import type { DataTableSortState } from "@/shared/ui-shared/DataTable";

const FILTER_PARAM_PREFIX = "f.";

export interface InventoryListUrlState {
  search: string;
  page: number;
  sort: DataTableSortState | null;
  columnFilters: Record<string, string[]>;
}

/**
 * Parse list query state (`q`, `page`, `sort`/`order`, and `f.<colKey>`) from
 * URL search params so reload, shareable links, and browser back/forward
 * restore the exact inventory list view.
 */
export function parseInventoryListUrlState(params: URLSearchParams): InventoryListUrlState {
  const search = params.get("q") ?? "";

  const rawPage = params.get("page");
  const parsedPage = rawPage !== null && /^\d+$/.test(rawPage) ? Number(rawPage) : 0;
  const page = Number.isSafeInteger(parsedPage) && parsedPage >= 0 ? parsedPage : 0;

  const sortKey = params.get("sort")?.trim() ?? "";
  const rawOrder = params.get("order")?.trim().toLowerCase();
  const sort: DataTableSortState | null =
    sortKey && (rawOrder === "asc" || rawOrder === "desc")
      ? { key: sortKey, dir: rawOrder }
      : null;

  const columnFilters: Record<string, string[]> = {};
  for (const key of new Set(params.keys())) {
    if (!key.startsWith(FILTER_PARAM_PREFIX)) continue;
    const colKey = key.slice(FILTER_PARAM_PREFIX.length).trim();
    if (!colKey) continue;
    const values = params
      .getAll(key)
      .map((value) => value.trim())
      .filter((value) => value.length > 0);
    if (values.length > 0) {
      columnFilters[colKey] = Array.from(new Set(values));
    }
  }

  return { search, page, sort, columnFilters };
}

/**
 * Write updated list query state into a cloned `URLSearchParams`, preserving
 * unrelated parameters (`entity`, `ordering`, `content_type`, `object_id`, …)
 * and omitting default/empty values.
 */
export function writeInventoryListUrlState(
  current: URLSearchParams,
  patch: Partial<InventoryListUrlState>,
): URLSearchParams {
  const next = new URLSearchParams(current);

  if (patch.search !== undefined) {
    if (patch.search) next.set("q", patch.search);
    else next.delete("q");
  }

  if (patch.page !== undefined) {
    if (Number.isInteger(patch.page) && patch.page > 0) next.set("page", String(patch.page));
    else next.delete("page");
  }

  if (patch.sort !== undefined) {
    if (patch.sort && patch.sort.key) {
      next.set("sort", patch.sort.key);
      next.set("order", patch.sort.dir);
    } else {
      next.delete("sort");
      next.delete("order");
    }
  }

  if (patch.columnFilters !== undefined) {
    for (const key of Array.from(next.keys())) {
      if (key.startsWith(FILTER_PARAM_PREFIX)) next.delete(key);
    }
    const entries = Object.entries(patch.columnFilters).sort(([a], [b]) => a.localeCompare(b));
    for (const [colKey, values] of entries) {
      const cleaned = Array.from(new Set(values.map((v) => v.trim()).filter(Boolean)));
      for (const value of cleaned) {
        next.append(`${FILTER_PARAM_PREFIX}${colKey}`, value);
      }
    }
  }

  return next;
}
