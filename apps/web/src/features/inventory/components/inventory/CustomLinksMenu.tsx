import { useMemo } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { ExternalLink } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import type { Resource } from "@/shared/api/types";
import { Button } from "@/shared/ui-primitives/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/shared/ui-primitives/dropdown-menu";
import {
  listCustomLinks,
  renderCustomLinkClient,
  resourceCustomLinkVariables,
  type RenderedCustomLink,
} from "@/features/inventory/customLinks";

interface CustomLinksMenuProps {
  objectType: string;
  resource: Resource;
  raw?: Record<string, unknown>;
}

/**
 * Shared external-links menu for inventory detail surfaces (PIP-392).
 * Evaluates applicability and URL policy locally via `renderCustomLinkClient`:
 * missing variables, forbidden schemes, or failed loads never break the detail
 * page and never leak unavailable fields. Every link exposes its destination
 * origin before navigation and sets `rel="noopener noreferrer"`.
 */
export default function CustomLinksMenu({ objectType, resource, raw }: CustomLinksMenuProps) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const canRead = can("READ", "INVENTORY");

  const linksQuery = useQuery({
    queryKey: ["inventory", "custom-links", objectType],
    queryFn: ({ signal }) => listCustomLinks({ object_type: objectType, enabled: true }, signal),
    enabled: canRead && Boolean(objectType),
    retry: false,
  });

  const resolvedLinks = useMemo<RenderedCustomLink[]>(() => {
    const items = linksQuery.data?.items ?? [];
    if (items.length === 0) return [];
    const variables = resourceCustomLinkVariables(resource, raw);
    const valid: RenderedCustomLink[] = [];
    for (const def of items) {
      const outcome = renderCustomLinkClient(def, variables);
      if (outcome.ok && outcome.link) {
        valid.push(outcome.link);
      }
    }
    return valid;
  }, [linksQuery.data, resource, raw]);

  if (!canRead || !objectType || linksQuery.isError || resolvedLinks.length === 0) {
    return null;
  }

  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button type="button" size="sm" variant="outline" data-testid="inventory-custom-links-trigger">
          <ExternalLink className="h-3.5 w-3.5" />
          <span>{t("inventory.customLinks.menuLabel")}</span>
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="w-72">
        {resolvedLinks.map((link) => (
          <DropdownMenuItem key={link.id} asChild>
            <a
              href={link.url}
              target={link.newWindow ? "_blank" : undefined}
              rel="noopener noreferrer"
              className="flex min-w-0 flex-col items-start gap-0.5 py-1.5"
            >
              <span className="flex w-full min-w-0 items-center justify-between gap-2">
                <span className="truncate font-medium">{link.label}</span>
                <ExternalLink className="h-3 w-3 shrink-0 text-muted-foreground" />
              </span>
              <span className="w-full truncate font-mono text-[11px] text-muted-foreground">
                {link.origin}
              </span>
            </a>
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
