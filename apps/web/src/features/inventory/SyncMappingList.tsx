import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useApiMutation } from "@/shared/api/hooks";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Link, useLocation, useNavigate, useSearchParams } from "react-router";
import { Plus, Layers, Activity, Pencil, Trash2 } from "lucide-react";
import { notify } from "@/shared/lib/notifications";

import PageChrome from "@/shared/ui-shared/PageChrome";
import RowActions from "@/shared/ui-shared/RowActions";
import { useInventoryRowActionFocus } from "./useInventoryRowActionFocus";
import { DropdownMenuItem } from "@/shared/ui-primitives/dropdown-menu";
import DataTable from "@/shared/ui-shared/DataTable";
import { Button } from "@/shared/ui-primitives/button";
import { Badge } from "@/shared/ui-primitives/badge";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/shared/ui-primitives/alert-dialog";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "@/shared/ui-primitives/popover";
import { InspectorCopyButton } from "@/shared/ui-shared/InspectorAction";
import { useDebouncedValue } from "@/shared/hooks/useDebouncedValue";
import { useTablePageSize } from "@/shared/hooks/useTablePageSize";
import EmptyState from "@/shared/ui-shared/EmptyState";
import SearchInput from "@/shared/ui-shared/SearchInput";
import type { DataTableSortState } from "@/shared/ui-shared/DataTable";
import {
  sanitizeDataTableColumnFilters,
  sanitizeDataTableSortState,
} from "@/shared/ui-shared/tableState";
import {
  buildSyncMappingsFilterParams,
  SYNC_MAPPINGS_TABLE_CONFIG,
} from "@/features/inventory/syncMappingsTableConfig";
import type { MappingConfiguration } from "@/shared/api/types";
import {
  listMappingConfigurations,
  deleteMappingConfiguration,
} from "@/features/inventory/sync-mapping-api";
import { getProvider, isCanonicalNotFound } from "@/features/inventory/sync-api";
import SectionLinks from "@/shared/ui-shared/SectionLinks";
import {
  isSyncId,
  syncProviderQueryKey,
  syncSourceDetailHref,
  syncSectionLinks,
  SYNC_PROVIDER_PARAM,
} from "./syncSections";
import {
  SYNC_MAPPINGS_ROUTE,
  syncMappingNavigation,
  type SyncMappingMode,
} from "./syncMappingRoutes";
/**
 * Rules of one source, and the same list addressed globally.
 *
 * `/inventory/sync/mappings` renders it standalone with page chrome. The source
 * detail mounts it as an embedded section through `providerId`, so the section
 * owns no h1/section links of its own and the provider column is not repeated.
 * Both modes share one table, one query and one permission contract.
 *
 * Pagination: client-side over grouped array. The backend returns raw
 * MappingConfiguration rows; grouping (by logical_id) happens on the
 * frontend in groupConfigs(). Server-side limit/offset would split groups
 * across pages, so client-side pagination over groups is the correct choice.
 * The list is small per-provider (typically < 50 logical configs).
 *
 * The visible list state (search, direction, sort, page) lives in the URL under
 * `rule*` params, so a reload, a section switch and the return from the editor
 * restore the same rows. The global and scoped lists share that contract.
 */

const RULE_SEARCH_PARAM = "ruleSearch";
const RULE_DIRECTION_PARAM = "ruleDirection";
const RULE_SORT_PARAM = "ruleSort";
const RULE_PAGE_PARAM = "rulePage";

const MAPPING_DIRECTIONS = ["pull", "push", "bidirectional"] as const;
type MappingDirection = (typeof MAPPING_DIRECTIONS)[number];

interface GroupedConfig {
  logical_id: string;
  name: string;
  latest: MappingConfiguration;
  olderVersions: MappingConfiguration[];
  provider_id: string;
}

function groupConfigs(items: MappingConfiguration[]): GroupedConfig[] {
  const byLogical = new Map<string, MappingConfiguration[]>();
  for (const item of items) {
    const group = byLogical.get(item.logical_id) ?? [];
    group.push(item);
    byLogical.set(item.logical_id, group);
  }

  return Array.from(byLogical.entries()).map(([logical_id, versions]) => {
    const sorted = [...versions].sort((a, b) => b.version - a.version);
    // byLogical only stores non-empty arrays (group.push runs before .set), so sorted[0] exists.
    const latest = sorted.find((v) => v.is_latest) ?? sorted[0]!;
    const olderVersions = sorted.filter((v) => v.id !== latest.id);
    return {
      logical_id,
      name: latest.name,
      latest,
      olderVersions,
      provider_id: latest.provider_id,
    };
  });
}

function parseDirection(value: string | null): MappingDirection | null {
  return MAPPING_DIRECTIONS.find((direction) => direction === value) ?? null;
}

function parseSort(value: string | null): DataTableSortState | null {
  if (!value) return null;
  const [key, dir] = value.split(":");
  if (!key || (dir !== "asc" && dir !== "desc")) return null;
  return { key, dir };
}

/** The URL stores a 1-based page (readable, no zero page); rows use a 0-based index. */
function parsePage(value: string | null): number {
  const parsed = Number(value);
  return Number.isInteger(parsed) && parsed > 1 ? parsed - 1 : 0;
}

interface SyncMappingListProps {
  /**
   * Provider whose rules this list shows. Set by the source detail section;
   * absent on the global rule list. The prop — not the route — defines the
   * scope, so the section and the standalone route cannot disagree.
   */
  providerId?: string;
}

const SyncMappingList = ({ providerId }: SyncMappingListProps) => {
  const location = useLocation();
  const { t } = useTranslation();
  const navigate = useNavigate();
  const [searchParams] = useSearchParams();
  const qc = useQueryClient();
  const { triggerProps, restoreFocus } = useInventoryRowActionFocus();
  // View-but-not-edit: hide create/edit/delete affordances the caller can't use.
  const { can, scopeKey } = usePermissions();
  const canCreate = can("CREATE", "INVENTORY");
  const canUpdate = can("UPDATE", "INVENTORY");
  const canDelete = can("DELETE", "INVENTORY");
  const [deleteTarget, setDeleteTarget] = useState<GroupedConfig | null>(null);
  const { value: pageSize, setValue: setPageSize } = useTablePageSize();
  const scopeProviderId = providerId?.trim() || undefined;

  const updateRuleParams = (mutate: (params: URLSearchParams) => void, replace = false) => {
    const params = new URLSearchParams(location.search);
    mutate(params);
    const qs = params.toString();
    void navigate(
      { pathname: location.pathname, search: qs ? `?${qs}` : "", hash: location.hash },
      { replace },
    );
  };
  const search = searchParams.get(RULE_SEARCH_PARAM) ?? "";
  const debouncedSearch = useDebouncedValue(search).trim();

  const directionFilter = parseDirection(searchParams.get(RULE_DIRECTION_PARAM));
  const columnFilters = useMemo(
    () =>
      sanitizeDataTableColumnFilters(
        directionFilter ? { direction: [directionFilter] } : {},
        SYNC_MAPPINGS_TABLE_CONFIG.filterColumns.map((column) => column.colKey),
      ),
    [directionFilter],
  );
  const sortState = sanitizeDataTableSortState(
    parseSort(searchParams.get(RULE_SORT_PARAM)),
    SYNC_MAPPINGS_TABLE_CONFIG.sortKeys,
  );
  const page = parsePage(searchParams.get(RULE_PAGE_PARAM));
  const filterParams = buildSyncMappingsFilterParams(columnFilters);

  const query = useQuery({
    queryKey: [
      "sync",
      "mapping-configurations",
      scopeProviderId,
      scopeKey,
      { search: debouncedSearch, sort: sortState, filters: columnFilters },
    ],
    queryFn: () =>
      listMappingConfigurations({
        provider_id: scopeProviderId,
        search: debouncedSearch || undefined,
        direction: filterParams.direction,
        sort: sortState?.key as
          | "name"
          | "versions"
          | "direction"
          | "provider_id"
          | undefined,
        order: sortState?.dir,
        limit: 500,
      }),
  });

  const deleteMutation = useApiMutation({
    mutationFn: (id: string) => deleteMappingConfiguration(id),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["sync", "mapping-configurations"] });
      notify("success", t("sync.mapping.deleted", "Configuration deleted"));
      setDeleteTarget(null);
    },
    onError: () => notify("error", t("sync.mapping.deleteFailed", "Delete failed")),
  });

  const handleDelete = () => {
    if (!deleteTarget || !canDelete || deleteMutation.isPending) return;
    deleteMutation.mutate(deleteTarget.latest.id);
  };

  /**
   * Editor target with the list origin: the visible `rule*` state and the hash
   * survive, and a scoped list adds its provider as `provider` so the editor can
   * return to the scoped list. `syncSourceDetailHref` strips that param again
   * when the editor builds the list link.
   */
  const editorTarget = (pathname: string) => {
    const params = new URLSearchParams(location.search);
    if (scopeProviderId) params.set(SYNC_PROVIDER_PARAM, scopeProviderId);
    const qs = params.toString();
    return { pathname, search: qs ? `?${qs}` : "", hash: location.hash };
  };

  const navToEditor = (id: string, mode: SyncMappingMode | "create") => {
    if (mode === "create") {
      const pathname = scopeProviderId
        ? `${syncSourceDetailHref(scopeProviderId, "rules")}/new`
        : `${SYNC_MAPPINGS_ROUTE}/new`;
      void navigate(editorTarget(pathname));
    } else {
      const target = syncMappingNavigation(location, id, mode);
      void navigate({ ...target, ...editorTarget(target.pathname) });
    }
  };

  const directionLabel = (direction: string) => {
    if (direction === "pull") return t("sync.mapping.directionPull", "Pull");
    if (direction === "push") return t("sync.mapping.directionPush", "Push");
    if (direction === "bidirectional") return t("sync.mapping.directionBidirectional", "Bidirectional");
    return direction;
  };

  const data = query.isSuccess ? query.data : undefined;
  const groups = groupConfigs(data?.items ?? []);
  const knownTotal = !!data && Number.isSafeInteger(data.total) && data.total >= data.items.length;
  const completeList = knownTotal && data.total === data.items.length;
  const incompleteLabel = t(knownTotal ? "sync.mapping.listIncomplete" : "sync.mapping.countUnknown");
  const denied = query.error instanceof ApiError && [401, 403].includes(query.error.status);
  const filtered = !!search.trim() || !!directionFilter;
  const directionFilterOptions = MAPPING_DIRECTIONS.map((direction) => ({
    value: direction,
    label: directionLabel(direction),
  }));
  const columns = [
    {
      key: "name",
      label: t("sync.mapping.nameColumn", "Name"),
      getSortValue: (group: GroupedConfig) => group.name,
      render: (group: GroupedConfig) => (
        <span className="text-sm font-medium text-foreground">{group.name}</span>
      ),
    },
    {
      key: "versions",
      label: t("sync.mapping.versionsLabel", "Versions"),
      getSortValue: (group: GroupedConfig) => group.latest.version,
      render: (group: GroupedConfig) => (
        <div className="flex items-center gap-1 flex-wrap">
          <span className="surface-chip px-2 py-0.5 rounded-full text-xs font-medium text-primary">
            v{group.latest.version}{group.latest.is_latest ? ` (${t("sync.mapping.latestBadge", "latest")})` : ""}
          </span>
          {group.olderVersions.slice(0, 2).map((v) => (
            <Button variant="ghost"
              type="button"
              key={v.id}
              onClick={(e) => {
                e.stopPropagation();
                navToEditor(v.id, "readonly");
              }}
              className="surface-chip px-2 py-0.5 rounded-full text-xs font-medium text-muted-foreground hover:text-foreground transition-colors"
            >
              v{v.version}
            </Button>
          ))}
          {group.olderVersions.length > 2 && (
            <Popover>
              <PopoverTrigger asChild>
                <Button variant="ghost"
                  type="button"
                  onClick={(e) => e.stopPropagation()}
                  aria-label={t("sync.mapping.moreVersionsLabel", {
                    count: group.olderVersions.length - 2,
                    defaultValue: "{{count}} older versions",
                  })}
                  className="surface-chip px-2 py-0.5 rounded-full text-xs font-medium text-muted-foreground hover:text-foreground transition-colors"
                >
                  {t("sync.mapping.moreVersions", {
                    count: group.olderVersions.length - 2,
                    defaultValue: "+{{count}} more",
                  })}
                </Button>
              </PopoverTrigger>
              <PopoverContent className="w-64 p-3 space-y-1.5">
                <p className="text-xs font-semibold text-foreground mb-2">
                  {t("sync.mapping.olderVersionsTitle", "Older versions")}
                </p>
                {group.olderVersions.slice(2).map((v) => (
                  <div key={v.id} className="flex items-center justify-between gap-2 text-xs">
                    <div className="text-muted-foreground min-w-0">
                      <span className="font-medium">v{v.version}</span>
                      {" — "}
                      {new Date(v.created_at).toLocaleDateString()}
                      {v.created_by && ` · ${v.created_by}`}
                    </div>
                    <Button
                      variant="ghost"
                      size="sm"
                      className="h-9 text-sm px-2 shrink-0"
                      onClick={() => navToEditor(v.id, "readonly")}
                    >
                      {t("view", "View")}
                    </Button>
                  </div>
                ))}
              </PopoverContent>
            </Popover>
          )}
          <InFlightStatus count={group.latest.in_flight_job_count} providerId={group.provider_id} />
        </div>
      ),
    },
    {
      key: "direction",
      label: t("sync.mapping.directionLabel", "Direction"),
      filterOptions: directionFilterOptions,
      getSortValue: (group: GroupedConfig) => group.latest.direction,
      render: (group: GroupedConfig) => (
        <span className="text-xs text-muted-foreground">
          {directionLabel(group.latest.direction)}
        </span>
      ),
    },
    ...(scopeProviderId
      ? []
      : [{
          key: "provider_id",
          label: t("sync.mapping.providerLabel", "Provider"),
          getSortValue: (group: GroupedConfig) => group.provider_id,
          render: (group: GroupedConfig) => <SourceCell providerId={group.provider_id} />,
        }]),
    {
      key: "actions",
      label: "",
      excludeFromSettings: true,
      render: (group: GroupedConfig) => canUpdate || canDelete ? (
        <RowActions label={`${t("actions")}: ${group.name}`} {...triggerProps(group.logical_id)}>
          {canUpdate && <DropdownMenuItem onSelect={() => navToEditor(group.latest.id, "edit")}><Pencil className="size-4" />{t("edit")}</DropdownMenuItem>}
          {canDelete && <DropdownMenuItem variant="destructive" onSelect={() => setDeleteTarget(group)}><Trash2 className="size-4" />{t("delete")}</DropdownMenuItem>}
        </RowActions>
      ) : null,
    },
  ];

  // Slice groups for the current page
  const pagedGroups = groups.slice(page * pageSize, (page + 1) * pageSize);

  const table = (
    <DataTable
      tableId="inventory.syncMappings"
      className="max-h-[65dvh] min-h-0"
      columns={columns}
      data={pagedGroups}
      getRowKey={(g) => g.logical_id}
      onRowClick={(group) => navToEditor(group.latest.id, "readonly")}
      loading={query.isLoading}
      // The table's error state owns the message. A backend body can carry
      // private detail, so only the fact of the failure is passed down.
      error={query.isError ? (denied ? t("inventory.sync.sourceDetail.readForbidden") : true) : undefined}
      onRetry={denied ? undefined : () => query.refetch()}
      sortState={sortState}
      onSortChange={(next) => {
        updateRuleParams((params) => {
          if (next) params.set(RULE_SORT_PARAM, `${next.key}:${next.dir}`);
          else params.delete(RULE_SORT_PARAM);
          params.delete(RULE_PAGE_PARAM);
        });
      }}
      columnFilters={columnFilters}
      onColumnFilterChange={(key, values) => {
        if (key !== "direction") return;
        const next = parseDirection(values[0] ?? null);
        updateRuleParams((params) => {
          if (next) params.set(RULE_DIRECTION_PARAM, next);
          else params.delete(RULE_DIRECTION_PARAM);
          params.delete(RULE_PAGE_PARAM);
        });
      }}
      pagination={data && (completeList || groups.length > 0) ? {
        page,
        pageSize,
        total: groups.length,
        onPageChange: (next) => {
          updateRuleParams((params) => {
            if (next > 0) params.set(RULE_PAGE_PARAM, String(next + 1));
            else params.delete(RULE_PAGE_PARAM);
          });
        },
        onPageSizeChange: (size) => {
          setPageSize(size);
          updateRuleParams((params) => params.delete(RULE_PAGE_PARAM), true);
        },
      } : undefined}
      emptyState={
        <EmptyState
          icon={Layers}
          title={!completeList ? incompleteLabel : filtered ? t("noResults") : t("sync.mapping.noConfigurations", "No mapping configurations yet.")}
          description={completeList && canCreate && !filtered ? t(
            "sync.mapping.noConfigurationsDescription",
            "Create your first configuration to define how fields sync.",
          ) : undefined}
          actionLabel={completeList && canCreate && !filtered && !scopeProviderId ? t("sync.mapping.newConfig", "New Configuration") : undefined}
          onAction={canCreate ? () => navToEditor("", "create") : undefined}
        />
      }
      toolbar={
        <>
          <SearchInput
            value={search}
            onValueChange={(value) => updateRuleParams((params) => {
              if (value) params.set(RULE_SEARCH_PARAM, value);
              else params.delete(RULE_SEARCH_PARAM);
              params.delete(RULE_PAGE_PARAM);
            }, true)}
            placeholder={t("sync.mapping.searchPlaceholder", "Search configurations…")}
          />
          {/* The section owns its heading; the create action still belongs here
              so the embedded list keeps the standalone permission contract. */}
          {scopeProviderId && canCreate && (
            <Button
              size="sm"
              className="h-9 text-sm gap-1"
              onClick={() => navToEditor("", "create")}
            >
              <Plus className="h-3 w-3" />
              {t("sync.mapping.newConfig", "New Configuration")}
            </Button>
          )}
        </>
      }
    />
  );
  const limitedNotice = data && !completeList && pagedGroups.length > 0
    ? <p role="status" className="text-sm text-muted-foreground">{incompleteLabel}</p>
    : null;

  const deleteDialog = (
    <AlertDialog open={!!deleteTarget} onOpenChange={(open) => !open && setDeleteTarget(null)}>
      <AlertDialogContent className="surface" onCloseAutoFocus={event => { event.preventDefault(); restoreFocus(); }}>
        <AlertDialogHeader>
          <AlertDialogTitle>{t("sync.mapping.deleteTitle", "Delete configuration")}</AlertDialogTitle>
          <AlertDialogDescription>
            {t("sync.mapping.confirmDelete", "Delete this configuration?")}
            {" "}{deleteTarget?.name}
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>{t("cancel")}</AlertDialogCancel>
          <AlertDialogAction disabled={!canDelete || deleteMutation.isPending} onClick={handleDelete} className="bg-destructive text-destructive-foreground hover:bg-destructive/90">
            {t("delete")}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );

  if (scopeProviderId) {
    return (
      <div className="flex min-w-0 flex-col gap-4">
        {limitedNotice}
        {table}
        {deleteDialog}
      </div>
    );
  }

  return (
    <div className="flex min-w-0 flex-col gap-6">
      <PageChrome
        title={t("inventory.sync.title")}
        icon={Activity}
        description={t("inventory.sync.description")}
        actions={
          canCreate ? (
            <Button
              size="sm"
              className="h-9 text-sm gap-1"
              onClick={() => navToEditor("", "create")}
            >
              <Plus className="h-3 w-3" />
              {t("sync.mapping.newConfig", "New Configuration")}
            </Button>
          ) : undefined
        }
      />

      <SectionLinks label={t("inventory.sync.sectionsLabel")} activeValue="mappings"
        items={syncSectionLinks(t, { mappings: completeList ? groups.length : undefined }, location, "mappings")} />

      {limitedNotice}
      {table}
      {deleteDialog}
    </div>
  );
};

// ── Source cell ──────────────────────────────────────────────────────────────

interface SourceCellProps {
  providerId: string;
}

/**
 * Readable source name for a global rules row. Only UUIDs address the provider
 * API; an unreadable id is never sent. The name is a read of the same canonical
 * provider record the source detail shows (`syncProviderQueryKey`), deduplicated
 * across rows. A failed read is stated as unavailable, never as a raw backend
 * error, and the UUID stays as the copyable secondary identifier.
 */
const SourceCell = ({ providerId }: SourceCellProps) => {
  const { t } = useTranslation();
  const { scopeKey } = usePermissions();
  const location = useLocation();
  const valid = isSyncId(providerId);
  const providerQuery = useQuery({
    queryKey: syncProviderQueryKey(providerId, scopeKey),
    queryFn: () => getProvider(providerId),
    enabled: valid,
    retry: false,
  });
  const status = providerQuery.error instanceof ApiError ? providerQuery.error.status : undefined;
  const denied = status === 401 || status === 403;
  const missing = isCanonicalNotFound(providerQuery.error);
  const name = providerQuery.isSuccess ? providerQuery.data.name : undefined;
  const label = name ?? (!valid
    ? t("inventory.sync.sourceDetail.notFound", "Source not found")
    : providerQuery.isError
      ? denied
        ? t("inventory.sync.sourceDetail.readForbidden", "Source access denied")
        : missing
          ? t("inventory.sync.sourceDetail.notFound", "Source not found")
          : t("sync.mapping.sourceNameUnavailable", "Source name unavailable")
      : t("loading"));

  return (
    <span className="flex min-w-0 flex-col gap-0.5">
      <Link
        to={syncSourceDetailHref(providerId, "overview", location)}
        className="truncate text-sm font-medium text-foreground hover:text-primary"
      >
        {label}
      </Link>
      <span className="group/inspector-row inline-flex min-w-0 items-center gap-1">
        <span className="break-all font-mono text-[11px] text-muted-foreground">{providerId}</span>
        <InspectorCopyButton label={t("sync.mapping.providerLabel", "Provider")} value={providerId} />
      </span>
    </span>
  );
};

// ── In-flight status ─────────────────────────────────────────────────────────

interface InFlightStatusProps {
  count: number | null | undefined;
  providerId: string;
}

/**
 * Truthful in-flight count. The mapping API reports a count, not run ids, and
 * the current wire constant is 0 even while a run is seeded, so 0/absent is an
 * unknown, not "no runs": only a positive count is displayed. The label links to
 * the source's run section, which exists independently of this mapping version.
 */
const InFlightStatus = ({ count, providerId }: InFlightStatusProps) => {
  const { t } = useTranslation();
  const location = useLocation();
  if (typeof count !== "number" || count <= 0) return null;

  return (
    <span className="inline-flex flex-wrap items-center gap-2">
      <span
        role="status"
        aria-label={t("sync.mapping.inFlightJobsLabel", { count, defaultValue: "{{count}} in-flight jobs" })}
        className="inline-flex items-center gap-1"
      >
        <Badge
          variant="secondary"
          className="h-4 gap-0.5 px-1.5 text-xs font-semibold bg-status-info/15 text-status-info border-status-info/30"
        >
          <Activity className="h-2.5 w-2.5" />
          {count} {t("sync.mapping.inFlightSuffix", "in-flight")}
        </Badge>
      </span>
      {isSyncId(providerId) && (
        <Link
          to={syncSourceDetailHref(providerId, "runs", location)}
          className="text-xs font-medium text-primary hover:underline"
        >
          {t("sync.mapping.sourceRunsAction", "Source runs")}
        </Link>
      )}
    </span>
  );
};

export default SyncMappingList;
