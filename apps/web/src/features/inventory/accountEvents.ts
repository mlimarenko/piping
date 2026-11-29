import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type ObjectSubscriptionEntry =
  components["schemas"]["ObjectSubscriptionEntry"];
export type UserNotificationEntry =
  components["schemas"]["UserNotificationEntry"];
export type UserNotificationListResponse =
  components["schemas"]["UserNotificationListResponse"];

export async function listMySubscriptions(): Promise<
  ObjectSubscriptionEntry[]
> {
  const res = unwrap(await apiClient.GET("/api/v1/account/subscriptions"));
  return res.items;
}

export async function subscribeToObject(body: {
  object_type: string;
  object_id: string;
  event_types?: string[];
}): Promise<ObjectSubscriptionEntry> {
  return unwrap(
    await apiClient.POST("/api/v1/account/subscriptions", {
      body,
    }),
  );
}

export async function unsubscribeFromObject(id: string): Promise<void> {
  unwrap(
    await apiClient.DELETE("/api/v1/account/subscriptions/{id}", {
      params: { path: { id } },
    }),
  );
}

export async function listMyNotifications(params?: {
  unread_only?: boolean;
  limit?: number;
}): Promise<UserNotificationListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/account/notifications", {
      params: { query: params ?? {} },
    }),
  );
}

export async function markNotificationRead(id: string): Promise<void> {
  unwrap(
    await apiClient.POST("/api/v1/account/notifications/{id}/read", {
      params: { path: { id } },
    }),
  );
}

export async function markAllNotificationsRead(): Promise<void> {
  unwrap(await apiClient.POST("/api/v1/account/notifications/read-all"));
}
