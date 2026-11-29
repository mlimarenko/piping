/**
 * Custom-fields REST surface (definitions, choice sets, per-entity secret
 * reveal). DTOs are derived from the generated OpenAPI schema — no hand-written
 * mirrors — and the typed `apiClient` + `unwrap` pattern is used throughout.
 *
 * The backend owns the contract; this module is a thin typed wrapper plus the
 * small amount of domain vocabulary the UI shares across the admin page and the
 * entity-detail custom-field section (field types, ui-visibility/editability
 * enums). `object_types` are inventory content-type UUIDs (see the note in
 * {@link CustomFieldDefinition}).
 */
import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";
import type { ListQuery, Paginated } from "@/shared/api/types";

// ── Generated DTO aliases ────────────────────────────────────────────────────

export type CustomFieldDefinition = components["schemas"]["CustomFieldDefinitionResponse"];
export type CustomFieldDefinitionCreatePayload =
  components["schemas"]["CustomFieldDefinitionCreatePayload"];
export type CustomFieldDefinitionUpdatePayload =
  components["schemas"]["CustomFieldDefinitionUpdatePayload"];
export type ChoiceSet = components["schemas"]["ChoiceSetResponse"];
export type ChoiceSetCreatePayload = components["schemas"]["ChoiceSetCreatePayload"];
export type ChoiceSetUpdatePayload = components["schemas"]["ChoiceSetUpdatePayload"];
export type Choice = components["schemas"]["ChoiceDto"];
export type ContentType = components["schemas"]["ContentTypeResponse"];
export type CustomFieldSubject = components["schemas"]["CustomFieldSubject"];

export interface CustomFieldDefinitionListParams extends ListQuery {
  sort?: string;
  order?: "asc" | "desc";
  search?: string;
  field_type?: string;
  group_name?: string;
  ui_visible?: string;
  ui_editable?: string;
  filter_logic?: string;
  choice_set_id?: string;
  related_object_type_id?: string;
  object_type_id?: string;
  subject?: string;
}

export interface ChoiceSetListParams extends ListQuery {
  sort?: string;
  order?: "asc" | "desc";
  search?: string;
}

// ── Field-type domain (shared vocabulary) ────────────────────────────────────

/** The 13 NetBox custom-field types, in the canonical backend order. */
export const FIELD_TYPES = [
  "text",
  "longtext",
  "integer",
  "decimal",
  "boolean",
  "date",
  "datetime",
  "url",
  "json",
  "select",
  "multiselect",
  "object",
  "multiobject",
] as const;

export type FieldType = (typeof FIELD_TYPES)[number];

export const UI_VISIBLE_OPTIONS = ["always", "if-set", "hidden"] as const;

export const UI_EDITABLE_OPTIONS = ["yes", "no", "hidden"] as const;

export const FILTER_LOGIC_OPTIONS = ["disabled", "loose", "exact"] as const;

/** Field types that draw their value from a choice set. */
export function isChoiceFieldType(type: string): boolean {
  return type === "select" || type === "multiselect";
}

/** Field types that reference another inventory object (need a related type). */
export function isObjectFieldType(type: string): boolean {
  return type === "object" || type === "multiobject";
}

/** Numeric field types that support min/max validation bounds. */
export function isNumericFieldType(type: string): boolean {
  return type === "integer" || type === "decimal";
}

/** Field types where a regex pattern is meaningful. */
export function supportsRegexValidation(type: string): boolean {
  return type === "text" || type === "longtext" || type === "url";
}

/** Field types that hold multiple values. */
export function isMultiFieldType(type: string): boolean {
  return type === "multiselect" || type === "multiobject";
}

export function parseTypedDefaultValue(
  fieldType: FieldType,
  raw: string,
  choiceSet?: ChoiceSet,
): { ok: true; value: unknown } | { ok: false } {
  const trimmed = raw.trim();
  if (trimmed === "") return { ok: true, value: null };

  if (fieldType === "boolean") {
    if (trimmed === "true") return { ok: true, value: true };
    if (trimmed === "false") return { ok: true, value: false };
    return { ok: false };
  }
  if (fieldType === "integer") {
    const n = Number(trimmed);
    return Number.isInteger(n) ? { ok: true, value: n } : { ok: false };
  }
  if (fieldType === "decimal") {
    const n = Number(trimmed);
    return Number.isFinite(n) ? { ok: true, value: n } : { ok: false };
  }
  if (fieldType === "json") {
    try {
      return { ok: true, value: JSON.parse(trimmed) as unknown };
    } catch {
      return { ok: false };
    }
  }
  const allowedChoices = choiceSet?.extra_choices ?? [];
  if (fieldType === "select") {
    if (allowedChoices.length > 0) {
      const allowed = new Set(allowedChoices.map((c) => c.value));
      if (!allowed.has(trimmed)) return { ok: false };
    }
    return { ok: true, value: trimmed };
  }
  if (fieldType === "multiselect") {
    let values: string[];
    if (trimmed.startsWith("[")) {
      try {
        const parsed: unknown = JSON.parse(trimmed);
        if (!Array.isArray(parsed) || !parsed.every((v) => typeof v === "string")) {
          return { ok: false };
        }
        values = parsed;
      } catch {
        return { ok: false };
      }
    } else {
      values = trimmed
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
    }
    if (allowedChoices.length > 0) {
      const allowed = new Set(allowedChoices.map((c) => c.value));
      if (values.some((v) => !allowed.has(v))) return { ok: false };
    }
    return { ok: true, value: values };
  }
  if (fieldType === "multiobject") {
    if (trimmed.startsWith("[")) {
      try {
        const parsed: unknown = JSON.parse(trimmed);
        if (!Array.isArray(parsed) || !parsed.every((v) => typeof v === "string")) {
          return { ok: false };
        }
        return { ok: true, value: parsed };
      } catch {
        return { ok: false };
      }
    }
    return {
      ok: true,
      value: trimmed
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean),
    };
  }
  return { ok: true, value: trimmed };
}

export function parseJsonValidationSchema(
  raw: string,
): { ok: true; value: Record<string, unknown> | null } | { ok: false } {
  const trimmed = raw.trim();
  if (trimmed === "") return { ok: true, value: null };
  try {
    const parsed: unknown = JSON.parse(trimmed);
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      return { ok: false };
    }
    return { ok: true, value: parsed as Record<string, unknown> };
  } catch {
    return { ok: false };
  }
}

// ── Definitions ──────────────────────────────────────────────────────────────

export async function listCustomFields(
  params?: CustomFieldDefinitionListParams,
): Promise<Paginated<CustomFieldDefinition>> {
  const raw = unwrap(
    await apiClient.GET("/api/v1/custom-fields", {
      params: { query: params },
    }),
  );
  return {
    items: raw.items ?? [],
    total: raw.total,
    limit: raw.limit,
    offset: raw.offset,
  };
}

export async function createCustomField(
  body: CustomFieldDefinitionCreatePayload,
): Promise<CustomFieldDefinition> {
  return unwrap(await apiClient.POST("/api/v1/custom-fields", { body }));
}

export async function updateCustomField(
  id: string,
  body: CustomFieldDefinitionUpdatePayload,
): Promise<CustomFieldDefinition> {
  return unwrap(
    await apiClient.PATCH("/api/v1/custom-fields/{id}", { params: { path: { id } }, body }),
  );
}

export async function deleteCustomField(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/custom-fields/{id}", { params: { path: { id } } });
}

// ── Content types ───────────────────────────────────────────────────────────

export async function listContentTypes(): Promise<ContentType[]> {
  return unwrap(await apiClient.GET("/api/v1/inventory/content-types"));
}

let contentTypeCatalog: Promise<ContentType[]> | undefined;
const contentTypeTokenById = new Map<string, string>();

/** Load the single content-type catalog once and index both directions. */
export async function ensureContentTypeCatalog(): Promise<void> {
  contentTypeCatalog ??= listContentTypes()
    .then((types) => {
      if (!Array.isArray(types)) throw new Error("Invalid content type catalog");
      for (const type of types) contentTypeTokenById.set(type.id, type.token);
      return types;
    })
    .catch((error: unknown) => {
      contentTypeCatalog = undefined;
      throw error;
    });
  await contentTypeCatalog;
}

/** Content-type UUID for a canonical `app_label.model` token, resolved through
 *  the single `/inventory/content-types` owner and cached for the session.
 *  Fails closed: an unregistered token is rejected instead of writing a guess. */
export async function contentTypeIdForToken(token: string): Promise<string> {
  await ensureContentTypeCatalog();
  const match = (await contentTypeCatalog!).find((type) => type.token === token);
  if (!match) throw new Error(`Unsupported content type ${token}`);
  return match.id;
}

/** Sync reverse lookup used by read projections; callers preload the catalog
 *  through `ensureContentTypeCatalog` before mapping a row. */
export function contentTypeTokenForId(id: string): string | undefined {
  return contentTypeTokenById.get(id);
}

// ── Choice sets ────────────────────────────────────────────────────────────

export async function listChoiceSets(params?: ChoiceSetListParams): Promise<Paginated<ChoiceSet>> {
  const raw = unwrap(
    await apiClient.GET("/api/v1/custom-field-choice-sets", {
      params: { query: params },
    }),
  );
  return {
    items: raw.items ?? [],
    total: raw.total,
    limit: raw.limit,
    offset: raw.offset,
  };
}

export async function createChoiceSet(body: ChoiceSetCreatePayload): Promise<ChoiceSet> {
  return unwrap(await apiClient.POST("/api/v1/custom-field-choice-sets", { body }));
}

export async function updateChoiceSet(
  id: string,
  body: ChoiceSetUpdatePayload,
): Promise<ChoiceSet> {
  return unwrap(
    await apiClient.PATCH("/api/v1/custom-field-choice-sets/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteChoiceSet(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/custom-field-choice-sets/{id}", {
    params: { path: { id } },
  });
}

// ── Per-entity secret reveal ────────────────────────────────────────────────

/** Entity-kind path segment for the reveal endpoint and entity-scoped logic. */
export type CustomFieldEntityKind =
  | "inventory.applicationrole" | "inventory.application" | "inventory.dataflowgroup"
  | "inventory.addressgroup" | "inventory.dataflow"
  | "virtual-circuit-terminations" | "l2vpns" | "l2vpn-terminations"
  | "vlan-translation-policies" | "vlan-translation-rules"
  | "cooling-sources" | "cooling-feeds" | "cooling-intakes" | "cooling-outflows"
  | "module-bay-types"
  | "module-type-profiles"
  | "circuit-group-assignments"
  | "wireless_lan_groups"
  | "wireless_lans"
  | "wireless_links"
  | "sites"
  | "site_types"
  | "device_roles"
  | "device_types"
  | "devices"
  | "regions"
  | "clusters"
  | "tenants"
  | "virtual-machines"
  | "virtual-machine-types"
  | "rack-groups"
  | "cable-bundles"
  | "fhrp-groups";

/**
 * Reveal the cleartext of an entity's secret custom fields. Succeeds only when
 * the caller may read that entity's secrets (the backend runs a per-entity
 * `Action::Secret` check and audit-logs the access). Returns a `name -> value`
 * map; non-secret values stay masked, secret values are resolved to cleartext
 * (or `null` when unset).
 */
export async function revealEntityCustomFields(
  entity: CustomFieldEntityKind,
  id: string,
  signal?: AbortSignal,
): Promise<Record<string, unknown>> {
  const result = unwrap(
    await apiClient.POST("/api/v1/inventory/{entity}/{id}/custom-fields/reveal", {
      params: { path: { entity, id } },
      signal,
    }),
  );
  const map = result.custom_fields;
  return map && typeof map === "object" && !Array.isArray(map)
    ? (map as Record<string, unknown>)
    : {};
}
