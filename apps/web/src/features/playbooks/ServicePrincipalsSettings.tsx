import { useTranslation } from "react-i18next";

import DataTable, { type Column } from "@/shared/ui-shared/DataTable";
import PageState from "@/shared/ui-shared/PageState";
import SearchInput from "@/shared/ui-shared/SearchInput";
import { useServerTable, type ServerTableListParams } from "@/shared/ui-shared/useServerTable";
import { Badge } from "@/shared/ui-primitives/badge";
import {
  listPlaybookServicePrincipals,
  type PlaybookServicePrincipalListItem,
} from "./api";

type Params = Parameters<typeof listPlaybookServicePrincipals>[0] & ServerTableListParams;

/**
 * Status colour only; the label stays in the existing
 * `playbooks.page.servicePrincipals.status` dictionary. An unknown token from a
 * newer backend keeps its raw text instead of being relabelled as a known state.
 */
function statusVariant(status: string): "status-active" | "status-neutral" | "status-failed" {
  if (status === "active") return "status-active";
  if (status === "revoked") return "status-failed";
  return "status-neutral";
}

/**
 * Settings surface for service principals: the canonical read-only list.
 *
 * Deliberately has no create, edit, revoke, delegation or credential action,
 * for any role. Identity lifecycle is not part of this surface; the list shows
 * the public identity (`name`, `description`, `status`) and nothing else. The
 * `?search=` seed and the page state (page, page size) come from
 * {@link useServerTable}, so a portal hit opens this real list with its term and
 * every adjacent list behaves the same way.
 */
export function ServicePrincipalsSettings() {
  const { t } = useTranslation();
  const principals = useServerTable<PlaybookServicePrincipalListItem, Params>({
    listFn: listPlaybookServicePrincipals,
    queryKey: ["playbooks", "service-principals"],
    sortKeys: [],
  });

  const columns: Column<PlaybookServicePrincipalListItem>[] = [
    {
      key: "name",
      label: t("name"),
      render: (principal) => (
        <div className="min-w-0">
          <span className="text-sm font-medium text-foreground">{principal.name}</span>
          <p className="line-clamp-2 text-xs text-muted-foreground">
            {principal.description || t("playbooks.page.servicePrincipals.noDescription")}
          </p>
        </div>
      ),
    },
    {
      key: "status",
      label: t("status"),
      render: (principal) => (
        <Badge variant={statusVariant(principal.status)} className="rounded-md">
          {t(`playbooks.page.servicePrincipals.status.${principal.status}`, principal.status)}
        </Badge>
      ),
    },
  ];

  return (
    <section
      aria-label={t("playbooks.page.servicePrincipals.title")}
      className="flex min-h-0 flex-1 flex-col"
    >
      <DataTable
        tableId="playbooks.servicePrincipals"
        className="min-h-0 flex-1"
        columns={columns}
        data={principals.query.data?.items ?? []}
        getRowKey={(principal) => principal.id}
        loading={principals.query.isPending}
        error={principals.query.isError ? principals.query.error : undefined}
        onRetry={principals.refresh}
        pagination={{
          page: principals.page,
          pageSize: principals.pageSize,
          total: principals.query.data?.total ?? 0,
          onPageChange: principals.setPage,
          onPageSizeChange: principals.setPageSize,
        }}
        toolbar={
          <SearchInput
            value={principals.search}
            onValueChange={principals.setSearch}
            placeholder={t("playbooks.page.servicePrincipals.searchPlaceholder")}
          />
        }
        emptyState={
          principals.search.trim()
            ? <PageState kind="empty" title={t("playbooks.page.servicePrincipals.noSearchResults")} />
            : <PageState
                kind="empty"
                title={t("playbooks.page.servicePrincipals.empty")}
                description={t("playbooks.page.servicePrincipals.emptyHint")}
              />
        }
      />
    </section>
  );
}
