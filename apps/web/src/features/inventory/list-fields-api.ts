import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type InventoryListField = components["schemas"]["InventoryListField"];
export type InventoryListFieldsResponse = components["schemas"]["InventoryListFieldsResponse"];

export async function listInventoryFields(
  context: string,
  { projection, ordering, signal }: { projection?: "ordering"; ordering?: string; signal?: AbortSignal } = {},
): Promise<InventoryListFieldsResponse> {
  return unwrap(await apiClient.GET("/api/v1/inventory/list-fields", {
    params: { query: { context, ...(projection && { projection }), ...(ordering !== undefined && { ordering }) } },
    ...(signal && { signal }),
  }));
}
