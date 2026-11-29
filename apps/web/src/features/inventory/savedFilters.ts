import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";
import type { InventoryListUrlState } from "./inventoryListUrlState";

export type SavedFilter = components["schemas"]["SavedFilterResponse"];
export type SavedFilterListResponse = components["schemas"]["SavedFilterListResponse"];
export type SavedFilterWriteRequest = components["schemas"]["SavedFilterWriteRequest"];
export type SavedFilterQueryAst = components["schemas"]["SavedFilterQueryAst"];
export type SavedFilterViewAst = components["schemas"]["SavedFilterViewAst"];
export type SavedFilterValidationIssue = components["schemas"]["SavedFilterValidationIssue"];
export type SavedFilterValidateResponse = components["schemas"]["SavedFilterValidateResponse"];

const FIELD_TOKEN_RE = /^[A-Za-z0-9_.-]{1,64}$/;

export async function listSavedFilters(
  params?: { object_type?: string; visibility?: "private" | "shared" },
  signal?: AbortSignal,
): Promise<SavedFilterListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/inventory/saved-filters", {
      params: { query: params },
      signal,
    }),
  );
}

export async function createSavedFilter(body: SavedFilterWriteRequest): Promise<SavedFilter> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/saved-filters", { body }),
  );
}

export async function updateSavedFilter(
  id: string,
  body: SavedFilterWriteRequest,
): Promise<SavedFilter> {
  return unwrap(
    await apiClient.PUT("/api/v1/inventory/saved-filters/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteSavedFilter(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/inventory/saved-filters/{id}", {
    params: { path: { id } },
  });
}

export async function validateSavedFilterAst(
  body: SavedFilterQueryAst,
): Promise<SavedFilterValidateResponse> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/saved-filters/validate", { body }),
  );
}

/**
 * Convert the canonical URL list state into a typed `SavedFilterQueryAst`.
 * Never embeds raw SQL or raw query strings.
 */
export function listUrlStateToQueryAst(state: InventoryListUrlState): SavedFilterQueryAst {
  const filters: Record<string, string[]> = {};
  for (const [key, values] of Object.entries(state.columnFilters)) {
    const cleaned = Array.from(new Set(values.map((v) => v.trim()).filter(Boolean)));
    if (cleaned.length > 0) {
      filters[key] = cleaned;
    }
  }
  return {
    search: state.search.trim() ? state.search.trim() : null,
    sort: state.sort?.key ?? null,
    order: state.sort?.dir ?? null,
    filters,
    view: null,
  };
}

export interface AppliedSavedFilterResult {
  valid: boolean;
  patch: Partial<InventoryListUrlState>;
  missingFields: string[];
  invalidIssues: string[];
}

/**
 * Convert a stored `SavedFilterQueryAst` back into an `InventoryListUrlState`
 * patch (resetting `page: 0`). Rejects invalid field tokens/sort orders without
 * executing them, and flags any filter key absent from `allowedFilterFields`
 * (e.g. a deleted custom field) in `missingFields` so the draft stays editable.
 */
export function queryAstToListUrlState(
  ast: SavedFilterQueryAst,
  allowedFilterFields?: ReadonlySet<string>,
): AppliedSavedFilterResult {
  const invalidIssues: string[] = [];
  const missingFields: string[] = [];

  if (ast.order && ast.order !== "asc" && ast.order !== "desc") {
    invalidIssues.push(`Unsupported sort order: ${ast.order}`);
  }
  if (ast.sort && !FIELD_TOKEN_RE.test(ast.sort)) {
    invalidIssues.push(`Invalid sort field: ${ast.sort}`);
  }

  const columnFilters: Record<string, string[]> = {};
  for (const [key, values] of Object.entries(ast.filters ?? {})) {
    if (!FIELD_TOKEN_RE.test(key)) {
      invalidIssues.push(`Invalid filter field: ${key}`);
      continue;
    }
    if (allowedFilterFields && !allowedFilterFields.has(key)) {
      missingFields.push(key);
      continue;
    }
    const cleaned = Array.from(new Set((values ?? []).map((v) => v.trim()).filter(Boolean)));
    if (cleaned.length > 0) {
      columnFilters[key] = cleaned;
    }
  }

  const sortDir: "asc" | "desc" | null =
    ast.order === "asc" || ast.order === "desc" ? ast.order : null;
  const sort = ast.sort && sortDir ? { key: ast.sort, dir: sortDir } : null;

  return {
    valid: invalidIssues.length === 0,
    patch: {
      search: ast.search ?? "",
      page: 0,
      sort,
      columnFilters,
    },
    missingFields,
    invalidIssues,
  };
}

export interface DataflowSavedContext {
  search: string;
  view: "topology" | "list";
  focus: string | null;
  status: string;
  application: string;
  group: string;
  transport: string;
  tag: string;
}

const VALID_DATAFLOW_VIEWS = new Set(["topology", "list"]);
const VALID_DATAFLOW_STATUSES = new Set(["all", "active", "draft", "disabled"]);

/**
 * Convert the URL-owned Dataflow context into the shared `SavedFilterQueryAst`
 * contract (`object_types: ["inventory.dataflow"]`, PIP-418).
 */
export function dataflowContextToQueryAst(ctx: DataflowSavedContext): SavedFilterQueryAst {
  const filters: Record<string, string[]> = {};
  if (ctx.status && ctx.status !== "all") filters.status = [ctx.status];
  if (ctx.transport) filters.transport = [ctx.transport];
  if (ctx.tag) filters.tag = [ctx.tag];
  return {
    search: ctx.search.trim() ? ctx.search.trim() : null,
    sort: null,
    order: null,
    filters,
    view: {
      mode: ctx.view,
      focus_id: ctx.focus || null,
      group_id: ctx.group || null,
      application_id: ctx.application || null,
    },
  };
}

export interface AppliedDataflowViewResult {
  valid: boolean;
  params: Record<string, string | null>;
  missingSelectors: string[];
  invalidIssues: string[];
}

/**
 * Convert a stored `SavedFilterQueryAst` back into Dataflow URL param changes.
 * Flags deleted/inaccessible application or group selectors in `missingSelectors`
 * without granting access or executing invalid view modes.
 */
export function queryAstToDataflowParams(
  ast: SavedFilterQueryAst,
  known?: {
    applicationIds?: ReadonlySet<string>;
    groupIds?: ReadonlySet<string>;
  },
): AppliedDataflowViewResult {
  const invalidIssues: string[] = [];
  const missingSelectors: string[] = [];

  const mode = ast.view?.mode ?? "topology";
  if (!VALID_DATAFLOW_VIEWS.has(mode)) {
    invalidIssues.push(`Unsupported Dataflow view mode: ${mode}`);
  }

  const status = ast.filters?.status?.[0] ?? "all";
  if (!VALID_DATAFLOW_STATUSES.has(status)) {
    invalidIssues.push(`Unsupported Dataflow status: ${status}`);
  }

  let application: string | null = ast.view?.application_id ?? null;
  if (application && known?.applicationIds && !known.applicationIds.has(application)) {
    missingSelectors.push(`application:${application}`);
    application = null;
  }

  let group: string | null = ast.view?.group_id ?? null;
  if (group && known?.groupIds && !known.groupIds.has(group)) {
    missingSelectors.push(`group:${group}`);
    group = null;
  }

  return {
    valid: invalidIssues.length === 0,
    params: {
      q: ast.search ?? null,
      view: VALID_DATAFLOW_VIEWS.has(mode) ? mode : "topology",
      focus: ast.view?.focus_id ?? null,
      page: null,
      status: status === "all" ? null : status,
      application,
      group,
      transport: ast.filters?.transport?.[0] ?? null,
      tag: ast.filters?.tag?.[0] ?? null,
    },
    missingSelectors,
    invalidIssues,
  };
}
