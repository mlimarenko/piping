import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Bookmark, BookmarkCheck } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Button } from "@/shared/ui-primitives/button";
import {
  deleteInventoryBookmark,
  INVENTORY_BOOKMARKS_KEY,
  isObjectBookmarked,
  listInventoryBookmarks,
  upsertInventoryBookmark,
} from "@/features/inventory/bookmarks";

interface BookmarkButtonProps {
  objectType: string;
  objectId: string;
  entityKey: string;
  label: string;
}

export default function BookmarkButton({
  objectType,
  objectId,
  entityKey,
  label,
}: BookmarkButtonProps) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const queryClient = useQueryClient();
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  const canRead = can("READ", "INVENTORY");

  const bookmarksQuery = useQuery({
    queryKey: INVENTORY_BOOKMARKS_KEY,
    queryFn: ({ signal }) => listInventoryBookmarks(signal),
    enabled: canRead && Boolean(objectType) && Boolean(objectId),
  });

  const bookmarked = isObjectBookmarked(
    bookmarksQuery.data?.items ?? [],
    objectType,
    objectId,
  );

  const toggleMutation = useMutation({
    mutationFn: async (currentlyBookmarked: boolean) => {
      if (currentlyBookmarked) {
        await deleteInventoryBookmark(objectType, objectId);
      } else {
        await upsertInventoryBookmark({
          object_type: objectType,
          object_id: objectId,
          entity_key: entityKey,
          label,
        });
      }
    },
    onSuccess: async () => {
      setErrorMessage(null);
      await queryClient.invalidateQueries({ queryKey: INVENTORY_BOOKMARKS_KEY });
    },
    onError: (err) => {
      setErrorMessage(
        err instanceof Error && err.message.trim()
          ? err.message
          : t("inventory.bookmarks.toggleError"),
      );
    },
  });

  if (!canRead || !objectType || !objectId) return null;

  return (
    <div className="inline-flex flex-wrap items-center gap-2">
      <Button
        type="button"
        size="sm"
        variant={bookmarked ? "secondary" : "outline"}
        aria-pressed={bookmarked}
        disabled={toggleMutation.isPending}
        onClick={() => toggleMutation.mutate(bookmarked)}
      >
        {bookmarked ? (
          <BookmarkCheck className="h-3.5 w-3.5" />
        ) : (
          <Bookmark className="h-3.5 w-3.5" />
        )}
        <span>
          {bookmarked
            ? t("inventory.bookmarks.bookmarked")
            : t("inventory.bookmarks.add")}
        </span>
      </Button>
      {errorMessage && (
        <span role="alert" className="text-xs text-status-negative">
          {errorMessage}
        </span>
      )}
    </div>
  );
}
