import type { ReactNode } from "react";
import { RotateCcw } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/shared/ui-primitives/button";
import PageState from "@/shared/ui-shared/PageState";
import { AccessDenied } from "@/shared/auth/permissions";
import { useAccessData, type AccessCollectionKey } from "./AccessDataContext";

export interface AccessCollectionBoundaryProps {
  collection: AccessCollectionKey;
  children: ReactNode;
}

/**
 * Renders one access-directory collection's own state and mounts `children`
 * only when that collection is readable.
 *
 * A caller without the entry decision, or a real HTTP 403 from the enabled
 * query, gets the access-denied panel — never an empty table that reads as
 * "there is nothing here". Any other failed fetch gets a retryable load error.
 * Children stay unmounted in both cases, so a table cannot fire its own reads
 * or offer actions for data it could not load. The denial panel is rendered
 * without page chrome: the workspace already owns the page title, and a section
 * must not replace it.
 */
export function AccessCollectionBoundary({ collection, children }: Readonly<AccessCollectionBoundaryProps>) {
  const { t } = useTranslation();
  const state = useAccessData().collections[collection];

  if (!state.permitted || state.isDenied) return <AccessDenied visible={false} />;
  if (state.isPending) return <PageState kind="loading" />;
  if (state.isError) {
    return (
      <PageState
        kind="error"
        description={state.error instanceof Error ? state.error.message : undefined}
        action={
          <Button size="sm" variant="outline" onClick={() => state.refetch()}>
            <RotateCcw className="h-3 w-3" />
            {t("retry")}
          </Button>
        }
      />
    );
  }
  return <>{children}</>;
}
