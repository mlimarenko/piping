/**
 * Canonical vocabulary of a monitoring target rule.
 *
 * A rule predicate is exactly the canonical backend contract: `kind`,
 * `platform`, `tag_ids`, `role_id`, `site_id`, `tenant_id` and `status`.
 * Fields combine with AND, values inside one field with OR. There is no name,
 * slug or free-form matcher, and the UI never submits a key the API would
 * reject.
 *
 * Identity values stay typed UUID strings end to end. The pickers bind option
 * ids (never labels), and the projections below keep the ids the operator
 * chose; display names are resolved separately and never submitted.
 */

import { COVERAGE_REASONS, type CoverageReason } from "./coverage";

export const TARGET_RULE_MATCH_FIELDS = [
  "kind",
  "platform",
  "tag_ids",
  "role_id",
  "site_id",
  "tenant_id",
  "status",
] as const;

export type TargetRuleMatchField = (typeof TARGET_RULE_MATCH_FIELDS)[number];

/** Fields whose values are typed inventory UUIDs. */
export const TARGET_RULE_UUID_FIELDS = [
  "platform",
  "tag_ids",
  "role_id",
  "site_id",
  "tenant_id",
] as const;

export type TargetRuleUuidField = (typeof TARGET_RULE_UUID_FIELDS)[number];

/** Canonical host kinds. `vm` belongs to assignment scopes and is not accepted. */
export const TARGET_RULE_KINDS = ["device", "virtual_machine"] as const;

export type TargetRuleKind = (typeof TARGET_RULE_KINDS)[number];

/** Draft shape bound to the field pickers: option ids, never names. */
export type TargetRuleMatchDraft = Record<TargetRuleMatchField, string[]>;

export interface TargetRuleDraftValues {
  match: TargetRuleMatchDraft;
  enabled: boolean;
  /** Ordered profile set; the order is stored and drives target order. */
  profile_ids: string[];
}

/** Number of host samples one preview page requests. */
export const TARGET_RULE_PREVIEW_HOST_LIMIT = 20;

/** Bounded inventory page one value picker requests at a time. */
export const TARGET_RULE_INVENTORY_PAGE_SIZE = 50;

/** Ceiling of selected inventory values whose display names one read resolves. */
export const TARGET_RULE_NAME_LOOKUP_LIMIT = 64;

export function emptyTargetRuleMatch(): TargetRuleMatchDraft {
  return {
    kind: [],
    platform: [],
    tag_ids: [],
    role_id: [],
    site_id: [],
    tenant_id: [],
    status: [],
  };
}

/** Explicit i18n keys for the canonical field vocabulary. */
export const TARGET_RULE_FIELD_LABEL_KEY: Record<TargetRuleMatchField, string> = {
  kind: "observability.targetRules.fields.kind",
  platform: "observability.targetRules.fields.platform",
  tag_ids: "observability.targetRules.fields.tag_ids",
  role_id: "observability.targetRules.fields.role_id",
  site_id: "observability.targetRules.fields.site_id",
  tenant_id: "observability.targetRules.fields.tenant_id",
  status: "observability.targetRules.fields.status",
};

/** Inventory entity that owns each UUID matcher vocabulary. */
export const TARGET_RULE_FIELD_ENTITY = {
  platform: "Platforms",
  tag_ids: "Tags",
  role_id: "Device Roles",
  site_id: "Sites",
  tenant_id: "Tenants",
} as const satisfies Record<TargetRuleUuidField, string>;

const UUID_PATTERN =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

export function isCanonicalUuid(value: string): boolean {
  return UUID_PATTERN.test(value);
}

/** Localised kind label owner; the canonical coverage kind vocabulary. */
export function targetRuleKindKey(value: string): string | null {
  if (value === "device") return "observability.coverage.kind.device";
  if (value === "virtual_machine") return "observability.coverage.kind.virtual_machine";
  if (value === "service") return "observability.coverage.kind.service";
  if (value === "ip_address") return "observability.coverage.kind.ip_address";
  return null;
}

function normalizeValues(
  field: TargetRuleMatchField,
  raw: unknown,
): string[] {
  if (!Array.isArray(raw)) return [];
  const seen = new Set<string>();
  const values: string[] = [];
  for (const item of raw) {
    if (typeof item !== "string") continue;
    const value = field === "status" ? item.trim().toLowerCase() : item.trim();
    if (!value || seen.has(value)) continue;
    seen.add(value);
    values.push(value);
  }
  return values;
}

/**
 * Read one stored or requested match into the draft shape.
 *
 * Only the canonical keys are read; a value that is not a string array is
 * ignored per field so a malformed row still opens for repair instead of
 * breaking the editor. The API rejects such a document on write, so nothing
 * outside this vocabulary can be persisted through this form.
 */
export function parseTargetRuleMatch(value: unknown): TargetRuleMatchDraft {
  const draft = emptyTargetRuleMatch();
  if (!value || typeof value !== "object" || Array.isArray(value)) return draft;
  const record = value as Record<string, unknown>;
  for (const field of TARGET_RULE_MATCH_FIELDS) {
    draft[field] = normalizeValues(field, record[field]);
  }
  return draft;
}

/** Remove empty fields and sort values, in canonical key order. */
export function toCanonicalTargetRuleMatch(
  draft: TargetRuleMatchDraft,
): Record<string, string[]> {
  const match: Record<string, string[]> = {};
  for (const field of TARGET_RULE_MATCH_FIELDS) {
    const values = [...new Set(draft[field].map((value) => value.trim()).filter(Boolean))].sort();
    if (values.length > 0) match[field] = values;
  }
  return match;
}

/** True when the stored predicate constrains nothing (matches every host). */
export function isUnconstrainedTargetRuleMatch(draft: TargetRuleMatchDraft): boolean {
  return TARGET_RULE_MATCH_FIELDS.every((field) => draft[field].length === 0);
}

/** Values that are not canonical UUIDs, keyed by UUID field. */
export function invalidTargetRuleUuidValues(
  draft: TargetRuleMatchDraft,
): TargetRuleUuidField[] {
  return TARGET_RULE_UUID_FIELDS.filter((field) =>
    draft[field].some((value) => !isCanonicalUuid(value)),
  );
}

/** Non-empty fields with their values, in canonical order, for chip rendering. */
export function targetRuleMatchChips(
  draft: TargetRuleMatchDraft,
): { field: TargetRuleMatchField; values: string[] }[] {
  return TARGET_RULE_MATCH_FIELDS.filter((field) => draft[field].length > 0).map(
    (field) => ({ field, values: draft[field] }),
  );
}

/**
 * Stable identity of a draft as the API would receive it.
 *
 * Used as the preview cache key and the authority token of a zero-match
 * confirmation: any change to the predicate, the enabled switch or the ordered
 * profile set produces a different key. Array order inside one field is not
 * semantic (OR), so it is normalized; profile order is semantic and is kept.
 */
export function targetRuleDraftKey(values: TargetRuleDraftValues): string {
  return JSON.stringify({
    match: toCanonicalTargetRuleMatch(values.match),
    enabled: values.enabled,
    profile_ids: [...values.profile_ids],
  });
}

/** Canonical request body content shared by preview and write. */
export function targetRuleDraftBody(values: TargetRuleDraftValues): {
  match: Record<string, string[]>;
  enabled: boolean;
  profile_ids: string[];
} {
  return {
    match: toCanonicalTargetRuleMatch(values.match),
    enabled: values.enabled,
    profile_ids: [...values.profile_ids],
  };
}

/**
 * Canonical exclusion reasons a preview host can carry.
 *
 * Derived from {@link COVERAGE_REASONS} so a reason added to the backend
 * contract cannot reach only one of the two screens. `no_assignment` is the one
 * coverage-only reason: a preview host always has the draft assignment.
 */
export const TARGET_RULE_PREVIEW_REASONS = COVERAGE_REASONS.filter(
  (reason): reason is Exclude<CoverageReason, "no_assignment"> => reason !== "no_assignment",
);

export type TargetRulePreviewReason = (typeof TARGET_RULE_PREVIEW_REASONS)[number];

export function isTargetRulePreviewReason(
  value: string | null | undefined,
): value is TargetRulePreviewReason {
  return TARGET_RULE_PREVIEW_REASONS.includes(value as TargetRulePreviewReason);
}

/**
 * Localised label owner of a preview reason: the canonical monitoring reason
 * copy. Unknown values return `null` so the caller renders a generic filtered
 * label instead of leaking a raw dynamic key or a backend string.
 */
export function targetRulePreviewReasonKey(
  value: string | null | undefined,
): string | null {
  return isTargetRulePreviewReason(value)
    ? `observability.monitoring.reason.${value}`
    : null;
}
