import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Bell, BellOff } from "lucide-react";
import { Button } from "@/shared/ui-primitives/button";
import {
  listMySubscriptions,
  subscribeToObject,
  unsubscribeFromObject,
} from "../../accountEvents";

interface FollowButtonProps {
  objectType: string;
  objectId: string;
}

export default function FollowButton({
  objectType,
  objectId,
}: Readonly<FollowButtonProps>) {
  const queryClient = useQueryClient();
  const queryKey = ["account-object-subscriptions"];

  const subsQuery = useQuery({
    queryKey,
    queryFn: listMySubscriptions,
  });

  const existing = (subsQuery.data ?? []).find(
    (sub) => sub.object_type === objectType && sub.object_id === objectId,
  );

  const toggleMutation = useMutation({
    mutationFn: async () => {
      if (existing) {
        await unsubscribeFromObject(existing.id);
      } else {
        await subscribeToObject({
          object_type: objectType,
          object_id: objectId,
        });
      }
    },
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey });
    },
  });

  const isFollowing = Boolean(existing);

  return (
    <Button
      type="button"
      size="sm"
      variant={isFollowing ? "secondary" : "outline"}
      aria-pressed={isFollowing}
      disabled={subsQuery.isPending || toggleMutation.isPending}
      onClick={() => toggleMutation.mutate()}
    >
      {isFollowing ? (
        <>
          <BellOff className="size-3.5" aria-hidden="true" />
          Following
        </>
      ) : (
        <>
          <Bell className="size-3.5" aria-hidden="true" />
          Follow
        </>
      )}
    </Button>
  );
}
