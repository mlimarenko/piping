import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type ObjectChangeEntry = components["schemas"]["ObjectChangeEntry"];
export type JournalEntry = components["schemas"]["JournalEntry"];
export type ObjectActivityResponse =
  components["schemas"]["ObjectActivityResponse"];
export type ActivityFilter = "all" | "changes" | "entries";
export type JournalKind = "info" | "success" | "warning" | "danger";

export function formatFieldLabel(key: string): string {
  return key
    .replace(/_id$/, "")
    .replace(/_/g, " ")
    .replace(/\b\w/g, (char) => char.toUpperCase());
}

export function formatDiffValue(value: unknown): string {
  if (value === null || value === undefined || value === "") return "—";
  if (typeof value === "boolean") return value ? "Yes" : "No";
  if (typeof value === "number") return String(value);
  if (typeof value === "string") {
    if (
      /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(
        value,
      )
    ) {
      return `ref:${value.slice(0, 8)}`;
    }
    return value.length > 120 ? `${value.slice(0, 117)}...` : value;
  }
  if (Array.isArray(value)) {
    return value.length === 0 ? "[]" : value.map(formatDiffValue).join(", ");
  }
  try {
    const serialized = JSON.stringify(value);
    return serialized.length > 120
      ? `${serialized.slice(0, 117)}...`
      : serialized;
  } catch {
    return "[object]";
  }
}

export async function getObjectActivity(params: {
  objectType: string;
  objectId: string;
  filter: ActivityFilter;
  limit?: number;
}): Promise<ObjectActivityResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/inventory/activity", {
      params: {
        query: {
          object_type: params.objectType,
          object_id: params.objectId,
          filter: params.filter,
          limit: params.limit ?? 50,
        },
      },
    }),
  );
}

export async function createJournalEntry(body: {
  object_type: string;
  object_id: string;
  kind: JournalKind;
  comments: string;
}): Promise<JournalEntry> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/journal-entries", {
      body,
    }),
  );
}

export async function updateJournalEntry(
  id: string,
  body: { kind?: JournalKind; comments: string },
): Promise<JournalEntry> {
  return unwrap(
    await apiClient.PATCH("/api/v1/inventory/journal-entries/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteJournalEntry(id: string): Promise<void> {
  unwrap(
    await apiClient.DELETE("/api/v1/inventory/journal-entries/{id}", {
      params: { path: { id } },
    }),
  );
}
