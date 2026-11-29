import type { components } from "@/shared/api/schema.gen";

/**
 * Pure shape guards for the inventory search payload.
 *
 * The Connections workspace reuses the inventory match dataset, and the portal
 * GlobalSearch validates every backend row before rendering it. Both consumers
 * read the generated schema types through these guards, so an invalid payload
 * becomes a rejected row instead of a crash or a guessed empty result.
 */

export type InventorySearchHit = components["schemas"]["InventorySearchHit"];
export type InventorySearchMatch = components["schemas"]["InventorySearchMatch"];
export type ObjectRef = components["schemas"]["ObjectRef"];

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

export function isObjectRef(value: unknown): value is ObjectRef {
  return record(value) && typeof value.object_type === "string" && typeof value.object_id === "string" && (value.label == null || typeof value.label === "string");
}

export function isInventorySearchMatch(match: unknown): match is InventorySearchMatch {
  return record(match) && typeof match.field === "string" && typeof match.label_key === "string" && (match.label == null || typeof match.label === "string") &&
    (typeof match.value === "boolean" || (typeof match.value === "number" && Number.isFinite(match.value) && Math.abs(match.value) <= Number.MAX_SAFE_INTEGER) || (typeof match.value === "string" && Array.from(match.value).length <= 160)) &&
    ["whole_field", "exact_token", "prefix", "substring", "filter"].includes(String(match.match_kind)) && ["builtin", "custom_field", "monitoring"].includes(String(match.source)) && (match.observed_at == null || typeof match.observed_at === "string") && (match.related_object == null || isObjectRef(match.related_object));
}

export function isInventorySearchHit(hit: unknown): hit is InventorySearchHit {
  return record(hit) && isObjectRef(hit.object) && Array.isArray(hit.path) && hit.path.every(isObjectRef) &&
    (hit.connection_target_id == null || typeof hit.connection_target_id === "string") &&
    Array.isArray(hit.matches) && hit.matches.length <= 4 && hit.matches.every(isInventorySearchMatch);
}

/**
 * One search reason worth showing next to a hit.
 *
 * The server already ordered `matches` by match kind and field priority (ranked
 * scalar search owner), so this projection never re-ranks: it removes a reason
 * that only repeats a value the row already shows, drops exact duplicate lines
 * and optionally keeps the first few reasons.
 */
export interface SearchHitReason {
  key: string;
  field: string;
  labelKey: string;
  label: string | null;
  value: string;
  relatedLabel: string | null;
}

/**
 * Values the calling row already renders, keyed by the typed server field id.
 * A match on that field with the same value would duplicate visible data; a
 * custom field that happens to hold the same text is a different identity and
 * stays.
 */
export interface SearchHitVisibleValues {
  name?: string;
  address?: string;
}

const VISIBLE_FIELD_IDENTITY: Record<keyof SearchHitVisibleValues, string> = {
  name: "name",
  address: "address",
};

function normalize(value: string): string {
  return value.trim().toLowerCase();
}

/** Visible reason projection shared by the portal search and the connections workspace. */
export function searchHitReasons(
  hit: { matches: readonly InventorySearchMatch[] },
  options: { title?: string; maxReasons?: number; visible?: SearchHitVisibleValues } = {},
): SearchHitReason[] {
  const visible: SearchHitVisibleValues = {
    ...options.visible,
    ...(options.title ? { name: options.visible?.name ?? options.title } : {}),
  };
  const reasons: SearchHitReason[] = [];
  const seen = new Set<string>();
  for (const [index, match] of hit.matches.entries()) {
    // The cap is a hard maximum: zero yields no reasons at all.
    if (options.maxReasons !== undefined && reasons.length >= options.maxReasons) break;
    const value = String(match.value).trim();
    if (!value) continue;
    const visibleValue = (Object.keys(VISIBLE_FIELD_IDENTITY) as (keyof SearchHitVisibleValues)[])
      .find((field) => VISIBLE_FIELD_IDENTITY[field] === match.field && visible[field] !== undefined);
    // A match whose value the row already shows on the same field says nothing new.
    if (visibleValue && normalize(value) === normalize(visible[visibleValue] ?? "")) continue;
    const relatedLabel = match.related_object?.label?.trim() || null;
    const identity = `${match.field}|${relatedLabel ?? ""}|${value}`;
    if (seen.has(identity)) continue;
    seen.add(identity);
    reasons.push({
      key: `${identity}|${index}`,
      field: match.field,
      labelKey: match.label_key || match.field,
      label: match.label?.trim() || null,
      value,
      relatedLabel,
    });
  }
  return reasons;
}
