import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type InventoryBookmark = components["schemas"]["InventoryBookmarkItem"];
export type InventoryBookmarkListResponse =
  components["schemas"]["InventoryBookmarkListResponse"];
export type InventoryBookmarkUpsertRequest =
  components["schemas"]["InventoryBookmarkUpsertRequest"];

export const INVENTORY_BOOKMARKS_KEY = ["inventory", "bookmarks"] as const;

export async function listInventoryBookmarks(
  signal?: AbortSignal,
): Promise<InventoryBookmarkListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/inventory/bookmarks", { signal }),
  );
}

export async function upsertInventoryBookmark(
  body: InventoryBookmarkUpsertRequest,
): Promise<InventoryBookmark> {
  return unwrap(
    await apiClient.PUT("/api/v1/inventory/bookmarks", { body }),
  );
}

export async function deleteInventoryBookmark(
  objectType: string,
  objectId: string,
): Promise<void> {
  await apiClient.DELETE("/api/v1/inventory/bookmarks/{object_type}/{object_id}", {
    params: { path: { object_type: objectType, object_id: objectId } },
  });
}

export function isObjectBookmarked(
  items: ReadonlyArray<InventoryBookmark>,
  objectType: string,
  objectId: string,
): boolean {
  const normalized = objectType.trim().toLowerCase();
  return items.some(
    (item) => item.object_type === normalized && item.object_id === objectId,
  );
}
