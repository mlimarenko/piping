import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Bell, CheckCheck } from "lucide-react";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import {
  listMyNotifications,
  markAllNotificationsRead,
  markNotificationRead,
} from "../../accountEvents";

export default function NotificationInboxPanel() {
  const queryClient = useQueryClient();
  const [unreadOnly, setUnreadOnly] = useState(false);

  const queryKey = ["account-notifications", unreadOnly];
  const inboxQuery = useQuery({
    queryKey,
    queryFn: () => listMyNotifications({ unread_only: unreadOnly }),
  });

  const invalidate = () =>
    queryClient.invalidateQueries({ queryKey: ["account-notifications"] });

  const markReadMutation = useMutation({
    mutationFn: (id: string) => markNotificationRead(id),
    onSuccess: invalidate,
  });

  const markAllMutation = useMutation({
    mutationFn: markAllNotificationsRead,
    onSuccess: invalidate,
  });

  const items = inboxQuery.data?.items ?? [];
  const unreadCount = inboxQuery.data?.unread_count ?? 0;

  return (
    <section
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
      aria-label="Notifications"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Bell className="size-4 text-muted-foreground" aria-hidden="true" />
          <h2 className="text-base font-semibold">Notifications</h2>
          <Badge variant={unreadCount > 0 ? "default" : "secondary"}>
            {unreadCount} unread
          </Badge>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            type="button"
            size="sm"
            variant={unreadOnly ? "secondary" : "outline"}
            onClick={() => setUnreadOnly((prev) => !prev)}
          >
            {unreadOnly ? "Showing unread" : "Unread only"}
          </Button>
          {unreadCount > 0 && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={markAllMutation.isPending}
              onClick={() => markAllMutation.mutate()}
            >
              <CheckCheck className="size-3.5" />
              Mark all read
            </Button>
          )}
        </div>
      </div>

      {inboxQuery.isPending && (
        <p className="text-xs text-muted-foreground">
          Loading notifications...
        </p>
      )}
      {inboxQuery.isError && (
        <div
          role="alert"
          className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive"
        >
          Failed to load notifications.
        </div>
      )}
      {!inboxQuery.isPending && !inboxQuery.isError && items.length === 0 && (
        <p className="text-xs text-muted-foreground">No notifications yet.</p>
      )}

      {items.length > 0 && (
        <ul className="flex flex-col gap-2">
          {items.map((item) => (
            <li
              key={item.id}
              className={`flex flex-wrap items-center justify-between gap-2 rounded-md border border-border p-3 text-sm ${
                item.is_read ? "bg-background opacity-75" : "bg-muted/30"
              }`}
            >
              <div className="flex flex-col gap-0.5">
                <div className="flex flex-wrap items-center gap-1.5">
                  <Badge variant="outline">{item.action}</Badge>
                  <span className="font-medium">{item.title}</span>
                </div>
                <span className="text-xs text-muted-foreground">
                  {new Date(item.created_at).toLocaleString()}
                </span>
              </div>
              {!item.is_read && (
                <Button
                  type="button"
                  size="sm"
                  variant="ghost"
                  disabled={markReadMutation.isPending}
                  onClick={() => markReadMutation.mutate(item.id)}
                >
                  Mark read
                </Button>
              )}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
