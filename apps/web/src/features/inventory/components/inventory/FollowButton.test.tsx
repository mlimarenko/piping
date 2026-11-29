import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import FollowButton from "./FollowButton";
import NotificationInboxPanel from "./NotificationInboxPanel";

const listSubsMock = vi.fn();
const subscribeMock = vi.fn();
const listNotifsMock = vi.fn();
const markAllReadMock = vi.fn();

vi.mock("../../accountEvents", () => ({
  listMySubscriptions: (...args: unknown[]) => listSubsMock(...args),
  subscribeToObject: (...args: unknown[]) => subscribeMock(...args),
  unsubscribeFromObject: vi.fn(),
  listMyNotifications: (...args: unknown[]) => listNotifsMock(...args),
  markNotificationRead: vi.fn(),
  markAllNotificationsRead: (...args: unknown[]) => markAllReadMock(...args),
}));

describe("FollowButton and NotificationInboxPanel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listSubsMock.mockResolvedValue([]);
    subscribeMock.mockResolvedValue({
      id: "sub-1",
      object_type: "dcim.device",
      object_id: "11111111-1111-4111-8111-111111111111",
      event_types: ["create", "update", "delete"],
      created_at: "2026-11-22T12:00:00Z",
    });
    listNotifsMock.mockResolvedValue({
      unread_count: 1,
      items: [
        {
          id: "notif-1",
          event_id: "evt-1",
          object_type: "dcim.device",
          object_id: "11111111-1111-4111-8111-111111111111",
          object_repr: "edge-01",
          action: "update",
          title: "update dcim.device edge-01",
          is_read: false,
          created_at: "2026-11-22T12:05:00Z",
        },
      ],
    });
    markAllReadMock.mockResolvedValue(undefined);
  });

  it("follows an object and marks notifications read", async () => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <FollowButton
          objectType="dcim.device"
          objectId="11111111-1111-4111-8111-111111111111"
        />
        <NotificationInboxPanel />
      </QueryClientProvider>,
    );

    const followBtn = await screen.findByRole("button", { name: "Follow" });
    await waitFor(() => expect(followBtn).not.toBeDisabled());
    fireEvent.click(followBtn);
    await waitFor(() => {
      expect(subscribeMock).toHaveBeenCalledWith({
        object_type: "dcim.device",
        object_id: "11111111-1111-4111-8111-111111111111",
      });
    });

    expect(
      await screen.findByText("update dcim.device edge-01"),
    ).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Mark all read" }));
    await waitFor(() => {
      expect(markAllReadMock).toHaveBeenCalled();
    });
  });
});
