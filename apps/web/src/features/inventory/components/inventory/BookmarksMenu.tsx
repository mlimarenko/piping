import { Link, useLocation } from "react-router";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Bookmark, Trash2 } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Button } from "@/shared/ui-primitives/button";
import { Popover, PopoverContent, PopoverTrigger } from "@/shared/ui-primitives/popover";
import {
  deleteInventoryBookmark,
  INVENTORY_BOOKMARKS_KEY,
  listInventoryBookmarks,
} from "@/features/inventory/bookmarks";
import {
  inventoryResourceDetailHref,
  isInventoryEntityKey,
} from "@/features/inventory/resourceLinks";

export default function BookmarksMenu() {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const location = useLocation();
  const queryClient = useQueryClient();

  const canRead = can("READ", "INVENTORY");
  const returnTo = `${location.pathname}${location.search}${location.hash}`;

  const bookmarksQuery = useQuery({
    queryKey: INVENTORY_BOOKMARKS_KEY,
    queryFn: ({ signal }) => listInventoryBookmarks(signal),
    enabled: canRead,
  });

  const removeMutation = useMutation({
    mutationFn: ({ objectType, objectId }: { objectType: string; objectId: string }) =>
      deleteInventoryBookmark(objectType, objectId),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: INVENTORY_BOOKMARKS_KEY });
    },
  });

  if (!canRead) return null;

  const items = bookmarksQuery.data?.items ?? [];

  return (
    <Popover>
      <PopoverTrigger asChild>
        <Button type="button" size="sm" variant="outline" data-testid="inventory-bookmarks-trigger">
          <Bookmark className="h-3.5 w-3.5" />
          <span>{t("inventory.bookmarks.title")}</span>
          {items.length > 0 && (
            <span className="rounded-full bg-muted px-1.5 font-mono text-[11px] tabular-nums">
              {items.length}
            </span>
          )}
        </Button>
      </PopoverTrigger>
      <PopoverContent align="start" className="w-72 p-3 text-xs">
        <p className="mb-2 font-semibold text-foreground">{t("inventory.bookmarks.title")}</p>
        {items.length === 0 ? (
          <p className="text-muted-foreground">{t("inventory.bookmarks.empty")}</p>
        ) : (
          <ul className="flex max-h-64 flex-col gap-1.5 overflow-y-auto">
            {items.map((item) => {
              const href = isInventoryEntityKey(item.entity_key)
                ? inventoryResourceDetailHref(item.entity_key, item.object_id, returnTo)
                : null;
              return (
                <li
                  key={`${item.object_type}:${item.object_id}`}
                  className="flex items-center justify-between gap-2 rounded border border-border/60 px-2 py-1.5"
                >
                  <div className="min-w-0 flex-1">
                    {href ? (
                      <Link
                        to={href}
                        className="block truncate font-medium text-primary underline underline-offset-2"
                      >
                        {item.label}
                      </Link>
                    ) : (
                      <span className="block truncate font-medium text-foreground">
                        {item.label}
                      </span>
                    )}
                    <span className="block truncate text-[11px] text-muted-foreground">
                      {item.entity_key}
                    </span>
                  </div>
                  <button
                    type="button"
                    aria-label={t("inventory.bookmarks.removeLabel", { name: item.label })}
                    disabled={removeMutation.isPending}
                    onClick={() =>
                      removeMutation.mutate({
                        objectType: item.object_type,
                        objectId: item.object_id,
                      })
                    }
                    className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </button>
                </li>
              );
            })}
          </ul>
        )}
      </PopoverContent>
    </Popover>
  );
}
