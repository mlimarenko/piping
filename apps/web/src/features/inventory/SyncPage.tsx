import { useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Link, useLocation, useNavigate, useSearchParams } from "react-router";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useApiMutation } from "@/shared/api/hooks";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { surfaceAccess } from "@/app/access";
import { ACCESS_CONTROL_ROUTE } from "@/features/access-control/accessDirectorySections";
import type { SyncProvider } from "@/shared/api/types";
import type { Column, DataTableFilterOption, DataTableSortState } from "@/shared/ui-shared/DataTable";
import PageChrome from "@/shared/ui-shared/PageChrome";
import DataTable from "@/shared/ui-shared/DataTable";
import FormField from "@/shared/ui-shared/FormField";
import EmptyState from "@/shared/ui-shared/EmptyState";
import InspectorPane from "@/shared/ui-shared/InspectorPane";
import PageState from "@/shared/ui-shared/PageState";
import {
  createProvider as apiCreateProvider,
  createSyncJob as apiCreateSyncJob,
  deleteProvider as apiDeleteProvider,
  getProvider as apiGetProvider,
  getSourcePrincipal,
  isCanonicalNotFound,
  listProviders as apiListProviders,
  updateProvider as apiUpdateProvider,
  updateSourcePrincipal,
} from "@/features/inventory/sync-api";
import { ApiError } from "@/shared/api/client";
import FormSection from "@/shared/ui-shared/FormSection";
import DefinitionGrid from "@/shared/ui-shared/DefinitionGrid";
import EntityEditorHost from "@/shared/ui-shared/EntityEditorHost";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { Switch } from "@/shared/ui-primitives/switch";
import { cn } from "@/shared/lib/utils";
import { useTablePageSize } from "@/shared/hooks/useTablePageSize";
import { useDebouncedValue } from "@/shared/hooks/useDebouncedValue";
import { useIsMobile } from "@/shared/hooks/use-mobile";
import { SEARCH_SEED_PARAM } from "@/shared/hooks/useSearchSeed";
import SearchInput from "@/shared/ui-shared/SearchInput";
import {
  mapDataTableSortKey,
  sanitizeDataTableColumnFilters,
  sanitizeDataTableSortState,
} from "@/shared/ui-shared/tableState";
import {
  Trash2, RefreshCw, Play, Plus, Loader2, Save,
  Eye, EyeOff, Globe, Plug, X,
  ChevronRight, Database,
} from "lucide-react";
import { notify } from "@/shared/lib/notifications";
import {
  buildSyncProvidersFilterParams,
  SYNC_PROVIDERS_TABLE_CONFIG,
} from "@/features/inventory/syncProvidersTableConfig";
import SectionLinks from "@/shared/ui-shared/SectionLinks";
import {
  isSyncId, SYNC_PROVIDER_PARAM, syncProviderNavigation, syncProviderQueryKey,
  syncSectionLinks, syncSourceDetailHref, syncSourceRunHref,
} from "./syncSections";
import SearchableSelect from "@/shared/ui-shared/SearchableSelect";
import type { SearchableSelectOption } from "@/shared/ui-shared/SearchableSelect";
import { listMappingConfigurations, isRunnableMappingConfiguration } from "@/features/inventory/sync-mapping-api";
import ConfirmDeleteDialog from "@/shared/ui-shared/ConfirmDeleteDialog";
import StatusChip from "@/shared/ui-shared/StatusChip";
import type { SourceServicePrincipal } from "./sync-api";
import SyncConnectionCheck from "./SyncConnectionCheck";
import { latestSyncJobQuery, syncRunHistoryKey, SyncRunStatus } from "./SyncSourceRuns";

/* ── Provider registry ── */
const PROVIDER_FILTER_PARAMS = { providerType: "sourceType", enabled: "sourceEnabled" } as const;

interface ProviderDef {
  id: string;
  name: string;
  icon: React.ElementType;
  color: string;
  description: string;
  fields: { key: string; label: string; placeholder: string; secret?: boolean; required?: boolean; inputType?: "url" }[];
  remoteEntities: string[];
}

function useProviders(): ProviderDef[] {
  const { t } = useTranslation();
  return [
    {
      id: "netbox",
      name: "NetBox",
      icon: Database,
      color: "text-status-positive",
      description: t("inventory.sync.providerNetboxDescription"),
      fields: [
        { key: "base_url", label: t("inventory.sync.netboxUrl"), placeholder: "https://netbox.example.com", required: true, inputType: "url" },
        { key: "api_token", label: t("inventory.sync.apiToken"), placeholder: "your-api-token-here", secret: true, required: true },
      ],
      remoteEntities: [
        "dcim.device", "dcim.site", "dcim.region", "dcim.device-role", "dcim.platform",
        "dcim.interface", "dcim.rack", "dcim.manufacturer",
        "virtualization.virtual-machine", "virtualization.cluster", "virtualization.vminterface",
        "tenancy.tenant", "tenancy.tenant-group",
        "ipam.ip-address", "ipam.prefix", "ipam.vlan", "ipam.vrf",
        "extras.tag", "extras.custom-field",
      ],
    },
    {
      id: "custom",
      name: "Custom API",
      icon: Globe,
      color: "text-status-info",
      description: t("inventory.sync.providerCustomDescription"),
      fields: [
        { key: "base_url", label: t("inventory.sync.baseUrl"), placeholder: "https://api.example.com", required: true, inputType: "url" },
        { key: "api_token", label: t("inventory.sync.bearerToken"), placeholder: "token", secret: true },
        { key: "auth_header", label: t("inventory.sync.authHeader"), placeholder: "Authorization" },
      ],
      remoteEntities: ["resource"],
    },
  ];
}

const SyncPage = () => {
  const { t } = useTranslation();
  const location = useLocation();
  const navigate = useNavigate();
  const providerDefs = useProviders();
  const qc = useQueryClient();
  const mobile = useIsMobile();
  const [paneWidth, setPaneWidth] = useState(384);
  const filterInput = useRef<HTMLInputElement>(null);
  const rowTrigger = useRef<HTMLTableRowElement>(null);
  const [searchParams] = useSearchParams();

  // View-but-not-edit: hide/lock mutation affordances the caller can't use.
  // Backend guards (ResourceType::Inventory): create_provider→Create,
  // update_provider→Update, delete_provider→Delete, validate_provider &
  // create_sync_job→Execute.
  const { can, scopeKey } = usePermissions();
  const canCreate = can("CREATE", "INVENTORY");
  const canUpdate = can("UPDATE", "INVENTORY");
  const canDelete = can("DELETE", "INVENTORY");
  const canExecute = can("EXECUTE", "INVENTORY");
  const { value: pageSize, setValue: setPageSize } = useTablePageSize();
  const search = searchParams.get(SEARCH_SEED_PARAM) ?? "";
  const debouncedSearch = useDebouncedValue(search);
  const pageParam = searchParams.get("sourcePage");
  const page = pageParam && /^\d{1,6}$/.test(pageParam) ? Number(pageParam) : 0;
  const [sortKey, sortDir] = (searchParams.get("sourceSort") ?? "").split(":");
  const sanitizedSortState = sanitizeDataTableSortState(
    sortKey && (sortDir === "asc" || sortDir === "desc") ? { key: sortKey, dir: sortDir } : null,
    SYNC_PROVIDERS_TABLE_CONFIG.sortKeys,
  );
  const sanitizedColumnFilters = sanitizeDataTableColumnFilters(
    {
      providerType: (searchParams.get(PROVIDER_FILTER_PARAMS.providerType) ?? "").split(",")
        .filter((value) => providerDefs.some((def) => def.id === value)),
      enabled: (searchParams.get(PROVIDER_FILTER_PARAMS.enabled) ?? "").split(",")
        .filter((value) => value === "true" || value === "false"),
    },
    Object.keys(PROVIDER_FILTER_PARAMS),
  );
  const filterParams = buildSyncProvidersFilterParams(sanitizedColumnFilters);
  const providersQuery = useQuery({
    queryKey: [
      "sync",
      "providers",
      scopeKey,
      {
        page,
        pageSize,
        search: debouncedSearch,
        sort: sanitizedSortState,
        filters: sanitizedColumnFilters,
      },
    ],
    queryFn: () =>
      apiListProviders({
        limit: pageSize,
        offset: page * pageSize,
        search: debouncedSearch.trim() || undefined,
        sort: mapDataTableSortKey(
          sanitizedSortState,
          SYNC_PROVIDERS_TABLE_CONFIG.sortKeyByColumn,
        ),
        order: sanitizedSortState?.dir,
        ...filterParams,
      }),
  });
  const providerList = providersQuery.isSuccess ? providersQuery.data : undefined;
  const providers = useMemo(() => providerList?.items ?? [], [providerList]);
  const [showAddDialog, setShowAddDialog] = useState(false);

  // The URL is the canonical source of provider selection (`?provider=<id>`), so
  // reload/back/forward keep the inspector identity, detail and actions. An
  // explicit param is authoritative and fails closed: when X is not on the
  // current page/filter, X is read once by its own id; when that read is denied
  // or the row is gone, the inspector shows unavailable instead of silently
  // switching to another row (no X→Y). Only a missing param falls back to the
  // first provider (root default).
  const providerParam = searchParams.get(SYNC_PROVIDER_PARAM);
  // Provider ids are UUIDs; any other value cannot address a provider, so it is
  // never sent as a path segment.
  const explicitProviderId = providerParam && isSyncId(providerParam)
    ? providerParam
    : null;
  const listedProvider = explicitProviderId
    ? providers.find((provider) => provider.id === explicitProviderId)
    : undefined;
  // Out-of-page selection: exactly one native read, only after the list page has
  // settled and only when the row is not in it.
  const listDenied = providersQuery.error instanceof ApiError && [401, 403].includes(providersQuery.error.status);
  const providerLookupQuery = useQuery({
    queryKey: syncProviderQueryKey(explicitProviderId ?? "", scopeKey),
    queryFn: () => apiGetProvider(explicitProviderId!),
    enabled: !!explicitProviderId && !listedProvider && providersQuery.isFetched && !listDenied,
    retry: false,
    staleTime: 0,
  });
  const selected = explicitProviderId && !listDenied
    ? listedProvider ?? (providerLookupQuery.isSuccess ? providerLookupQuery.data : null)
    : providerParam === null && !mobile ? providers[0] ?? null : null;
  const selectedDef = selected ? providerDefs.find((d) => d.id === selected.providerId) : null;
  const providerResolving =
    !!explicitProviderId && !listDenied && !selected && providerLookupQuery.isPending;
  const providerUnavailable = !!providerParam && !selected && !providerResolving;

  const updateTableUrl = (key: string, value: string, resetPage = true, replace = false) => {
    const next = new URLSearchParams(location.search);
    if (value) next.set(key, value);
    else next.delete(key);
    if (resetPage) next.delete("sourcePage");
    if (selected) {
      if (listedProvider || providerParam === null) qc.setQueryData(syncProviderQueryKey(selected.id, scopeKey), selected);
      if (providerParam === null) next.set(SYNC_PROVIDER_PARAM, selected.id);
    }
    void navigate({ pathname: location.pathname, search: next.toString(), hash: location.hash }, { replace });
  };
  const closeInspector = () => {
    // At the desktop entry URL an unselected list previews the first row.
    // An explicit clear must not immediately reopen that automatic preview.
    void navigate(syncProviderNavigation(location, mobile ? null : ""));
    if (!mobile) restoreInspectorFocus();
  };
  const restoreInspectorFocus = () => {
    if (rowTrigger.current?.isConnected) rowTrigger.current.focus();
    else filterInput.current?.focus();
  };
  const invalidate = () => qc.invalidateQueries({ queryKey: ["sync", "providers"] });

  const createMutation = useApiMutation({
    mutationFn: (body: Omit<SyncProvider, "id" | "secretFields">) =>
      apiCreateProvider(body),
    onSuccess: (created) => {
      void invalidate();
      void navigate(syncProviderNavigation(location, created.id), { replace: true });
      setShowAddDialog(false);
      notify("success", t("inventory.sync.providerAdded", { name: created.name }));
    },
    onError: (err: ApiError) => notify("error", err.message || t("inventory.sync.createFailed")),
  });

  const updateMutation = useApiMutation({
    mutationFn: ({ id, body }: { id: string; body: Partial<SyncProvider> }) =>
      apiUpdateProvider(id, body),
    onSuccess: (provider, variables) => {
      void invalidate();
      qc.setQueryData(syncProviderQueryKey(provider.id, scopeKey), provider);
      // Only the connection-settings form persists `config`; the enable/disable
      // toggle is a separate, single-field action that must not claim a
      // "configuration saved" result.
      if (variables.body.config) {
        notify("success", t("inventory.sync.configSaved"));
      }
    },
    onError: (err: ApiError) => notify("error", err.message || t("inventory.sync.updateFailed")),
  });

  const deleteMutation = useApiMutation({
    mutationFn: (id: string) => apiDeleteProvider(id),
    onSuccess: (_result, id) => {
      void invalidate();
      qc.removeQueries({ queryKey: syncProviderQueryKey(id, scopeKey), exact: true });
      notify("success", t("inventory.sync.providerRemoved"));
    },
    onError: (err: ApiError) => notify("error", err.message || t("inventory.sync.deleteFailed")),
  });

  const runSyncMutation = useApiMutation({
    mutationFn: ({ providerId, mappingRef }: { providerId: string; mappingRef: string }) =>
      apiCreateSyncJob(providerId, mappingRef),
    onSuccess: (_job, { providerId }) => {
      notify("success", t("inventory.sync.syncStarted"));
      void invalidate();
      void qc.invalidateQueries({ queryKey: ["sync", "latest-job"] });
      void qc.invalidateQueries({ queryKey: syncRunHistoryKey(providerId) });
    },
    onError: (err: ApiError) => notify("error", err.message || t("inventory.sync.syncFailed")),
  });

  const addProvider = (providerId: string, name: string, config: Record<string, string>) => {
    createMutation.mutate({
      providerId,
      name,
      config,
      enabled: true,
    });
  };

  const updateProviderLocal = (id: string, patch: Partial<SyncProvider>) => {
    updateMutation.mutate({ id, body: patch });
  };

  const saveProviderConnection = (id: string, config: Record<string, string>) =>
    updateMutation.mutateAsync({ id, body: { config } });

  const deleteProvider = (id: string) => {
    deleteMutation.mutate(id);
  };

  const providerTypeOptions = useMemo<DataTableFilterOption[]>(
    () =>
      providerDefs.map((providerDef) => ({
        value: providerDef.id,
        label: providerDef.name,
      })),
    [providerDefs],
  );
  const enabledOptions = useMemo<DataTableFilterOption[]>(
    () => [
      {
        value: "true",
        label: t("enabled"),
      },
      {
        value: "false",
        label: t("disabled"),
      },
    ],
    [t],
  );
  const columns = useMemo<Column<SyncProvider>[]>(
    () => [
      {
        key: "name",
        label: t("name"),
        sortable: true,
        getSortValue: (provider) => provider.name,
        render: (provider) => {
          const def = providerDefs.find((entry) => entry.id === provider.providerId);
          return (
            <div className="flex min-w-0 items-center gap-2.5">
              <div className="flex size-9 shrink-0 items-center justify-center rounded-md surface-inset">
                {def ? <def.icon className={cn("h-3.5 w-3.5", def.color)} /> : <Plug className="h-3.5 w-3.5 text-muted-foreground" />}
              </div>
              <div className="min-w-0">
                <div className="truncate text-xs font-medium text-foreground">{provider.name}</div>
              </div>
            </div>
          );
        },
      },
      {
        key: "providerType",
        label: t("inventory.sync.providerType", { defaultValue: "Provider type" }),
        sortable: true,
        filterable: true,
        filterOptions: providerTypeOptions,
        getSortValue: (provider) => provider.providerId,
        render: (provider) => {
          const def = providerDefs.find((entry) => entry.id === provider.providerId);
          return (
            <span className="truncate text-xs text-muted-foreground">
              {def?.name ?? provider.providerId}
            </span>
          );
        },
      },
      {
        key: "enabled",
        label: t("enabled"),
        sortable: true,
        filterable: true,
        filterOptions: enabledOptions,
        getSortValue: (provider) => provider.enabled,
        render: (provider) => (
          <span className={cn("text-xs font-medium", provider.enabled ? "text-status-positive" : "text-muted-foreground")}>
            {provider.enabled ? t("enabled") : t("disabled")}
          </span>
        ),
      },
    ],
    [enabledOptions, providerDefs, providerTypeOptions, t],
  );
  const lookupStatus = providerLookupQuery.error instanceof ApiError ? providerLookupQuery.error.status : undefined;
  const lookupDenied = listDenied || lookupStatus === 401 || lookupStatus === 403;
  const lookupMissing = !explicitProviderId || isCanonicalNotFound(providerLookupQuery.error);
  const lookupFailed = !lookupDenied && !lookupMissing && providerLookupQuery.isError;
  const showInspector = selected || providerResolving || providerUnavailable;

  return (
    <div className="flex min-w-0 flex-col gap-6">
      <PageChrome title={t("inventory.sync.title")} description={t("inventory.sync.description")}
        actions={
          canCreate ? (
            <Button size="sm" className="h-9 text-sm gap-1" onClick={() => setShowAddDialog(true)}>
              <Plus className="h-3 w-3" /> {t("inventory.sync.addProvider")}
            </Button>
          ) : undefined
        }
      />

      <SectionLinks label={t("inventory.sync.sectionsLabel")} activeValue="providers"
        items={syncSectionLinks(t, { providers: providerList?.total }, location, "providers", explicitProviderId ?? undefined)} />

      <div className="flex min-w-0 flex-col items-start gap-6 md:flex-row">
        <DataTable
          tableId="inventory.syncProviders"
          className="max-h-[60vh] min-h-0 min-w-0 w-full flex-1"
          columns={columns}
          data={providers}
          getRowKey={(provider) => provider.id}
          selectedRow={selected ?? null}
          onRowClick={(provider, row) => {
            rowTrigger.current = row;
            qc.setQueryData(syncProviderQueryKey(provider.id, scopeKey), provider);
            return navigate(syncProviderNavigation(location, provider.id));
          }}
          loading={providersQuery.isPending}
          error={providersQuery.isError ? t(listDenied ? "inventory.sync.sourceDetail.readForbidden" : "inventory.sync.loadFailed") : undefined}
          onRetry={listDenied ? undefined : () => providersQuery.refetch()}
          sortState={sanitizedSortState}
          onSortChange={(next: DataTableSortState | null) => updateTableUrl("sourceSort", next ? `${next.key}:${next.dir}` : "")}
          columnFilters={sanitizedColumnFilters}
          onColumnFilterChange={(key, values) => {
            const param = PROVIDER_FILTER_PARAMS[key as keyof typeof PROVIDER_FILTER_PARAMS];
            if (param) updateTableUrl(param, values.join(","));
          }}
          pagination={providerList && {
            page,
            pageSize,
            total: providerList.total,
            onPageChange: (next) => updateTableUrl("sourcePage", next ? String(next) : "", false),
            onPageSizeChange: (next) => {
              setPageSize(next);
              updateTableUrl("sourcePage", "", false, true);
            },
          }}
          emptyState={
            <EmptyState
              icon={Plug}
              title={search || Object.keys(sanitizedColumnFilters).length ? t("noResults") : t("inventory.sync.noProvidersConfigured")}
              actionLabel={canCreate && !search && !Object.keys(sanitizedColumnFilters).length ? t("inventory.sync.addProvider") : undefined}
              onAction={() => setShowAddDialog(true)}
            />
          }
          toolbar={
            <SearchInput
              ref={filterInput}
              value={search}
              onValueChange={(value) => updateTableUrl(SEARCH_SEED_PARAM, value, true, true)}
              placeholder={t("inventory.sync.searchProviders")}
              containerClassName="mr-auto"
            />
          }
        />

        {showInspector && (
          <InspectorPane
            title={selected?.name ?? t("inventory.sync.inspectorTitle")}
            width={paneWidth}
            onResize={setPaneWidth}
            overlay={false}
            mobile={mobile}
            outsideFilter={!!selected && !!explicitProviderId && !listedProvider && !!providerList}
            onClose={closeInspector}
            onCloseAutoFocus={(event) => { event.preventDefault(); restoreInspectorFocus(); }}
          >
            <div className="flex shrink-0 items-center justify-between gap-2 border-b border-border p-2">
              {selected && <Button asChild variant="ghost" size="sm">
                <Link to={syncSourceDetailHref(selected.id, "overview", location)}>{t("inventory.sync.sourceDetail.open")}</Link>
              </Button>}
              <Button variant="ghost" size="icon" className="ml-auto" aria-label={t("close")} onClick={closeInspector}>
                <X className="size-4" aria-hidden />
              </Button>
            </div>
            <div className="flex min-h-0 min-w-0 flex-col overflow-y-auto p-3">
              {selected && selectedDef ? (
                <ProviderInspector
                  key={selected.id}
                  provider={selected}
                  def={selectedDef}
                  canUpdate={canUpdate}
                  canDelete={canDelete}
                  canExecute={canExecute}
                  saving={updateMutation.isPending}
                  running={runSyncMutation.isPending}
                  onSave={(config) => saveProviderConnection(selected.id, config)}
                  onToggleEnabled={(enabled) => updateProviderLocal(selected.id, { enabled })}
                  onDelete={() => deleteProvider(selected.id)}
                  onRefresh={() => {
                    if (listedProvider || !explicitProviderId) void providersQuery.refetch();
                    else void providerLookupQuery.refetch();
                  }}
                  onRunSync={(mappingRef) => runSyncMutation.mutate({
                    providerId: selected.id,
                    mappingRef,
                  })}
                />
              ) : providerResolving ? <PageState kind="loading" /> : providerUnavailable && (
                <PageState
                  kind="error"
                  title={t(lookupDenied ? "inventory.sync.sourceDetail.readForbidden"
                    : lookupFailed ? "inventory.sync.sourceDetail.loadFailed" : "inventory.sync.sourceDetail.notFound")}
                  action={<Button variant="outline" onClick={() => {
                    if (lookupFailed) void providerLookupQuery.refetch();
                    else void navigate(syncProviderNavigation(location, null), { replace: true });
                  }}>{t(lookupFailed ? "retry" : "inventory.sync.clearProviderSelection")}</Button>}
                />
              )}
            </div>
          </InspectorPane>
        )}
      </div>

      <SyncProviderEditor open={showAddDialog} onOpenChange={setShowAddDialog} onAdd={addProvider} />
    </div>
  );
};

/* ── Provider Inspector ── */
const ProviderInspector = ({ provider, def, canUpdate, canDelete, canExecute, saving, running, onSave, onToggleEnabled, onDelete, onRefresh, onRunSync }: {
  provider: SyncProvider; def: ProviderDef;
  canUpdate: boolean;
  canDelete: boolean;
  canExecute: boolean;
  saving: boolean;
  running: boolean;
  onSave: (config: Record<string, string>) => Promise<unknown>;
  onToggleEnabled: (enabled: boolean) => void;
  onDelete: () => void;
  onRefresh: () => void;
  onRunSync: (mappingRef: string) => void;
}) => {
  const { t } = useTranslation();
  const { scopeKey } = usePermissions();
  // Pending edits, seeded once per selected provider (the parent remounts this
  // inspector with `key={provider.id}`). Non-secret fields prefill from the wire
  // config; secret fields always start blank because the wire never returns the
  // stored value, and an unchanged blank must not overwrite it.
  const [draft, setDraft] = useState<Record<string, string>>(() => {
    const initial: Record<string, string> = {};
    for (const field of def.fields) {
      if (!field.secret) initial[field.key] = provider.config[field.key] ?? "";
    }
    return initial;
  });
  const [secretDrafts, setSecretDrafts] = useState<Record<string, string>>({});
  const [revealed, setRevealed] = useState<Record<string, boolean>>({});
  const [errors, setErrors] = useState<Record<string, string>>({});
  const inputRefs = useRef<Record<string, HTMLInputElement | null>>({});

  // A sync job pins one immutable mapping configuration version. The picker
  // lists the provider's configurations and sends the canonical
  // `<logical_id>:<version>` reference — never a free-form or implicit version.
  const [mappingRef, setMappingRef] = useState("");
  const mappingConfigsQuery = useQuery({
    queryKey: ["sync", "mapping-configurations", provider.id, scopeKey],
    queryFn: () => listMappingConfigurations({ provider_id: provider.id, limit: 200, offset: 0 }),
  });
  const mappingConfigs = mappingConfigsQuery.data?.items ?? [];
  // Only the supported job shape is runnable: an active config that pulls into
  // the local inventory with source-wins resolution. The predicate is explicit
  // about the target, so a provider-target config is never offered as runnable.
  const mappingItems = mappingConfigs.map((config) => ({
    // The wire `id` is the canonical MappingRef `<logical_id>:<version>`.
    id: config.id,
    label: `${config.name} · v${config.version}`,
    searchText: config.logical_id,
    disabled: !isRunnableMappingConfiguration(config),
  }));
  const selectedMapping =
    mappingConfigs.find((config) => config.id === mappingRef) ?? null;
  const selectedMappingRunnable =
    selectedMapping != null && isRunnableMappingConfiguration(selectedMapping);
  const hasRunnableMapping = mappingConfigs.some(isRunnableMappingConfiguration);

  const secretHasValue = (key: string) =>
    provider.secretFields.find((secret) => secret.fieldKey === key)?.hasValue ?? false;

  // Only meaningful edits become the PATCH body: a blank secret is omitted so
  // the backend merge keeps the stored write-only value, and an unchanged field
  // is omitted so an unrelated config key is never overwritten.
  const buildPatch = (): Record<string, string> => {
    const patch: Record<string, string> = {};
    for (const field of def.fields) {
      if (field.secret) {
        const value = (secretDrafts[field.key] ?? "").trim();
        if (value) patch[field.key] = value;
      } else {
        const value = draft[field.key] ?? "";
        if (value !== (provider.config[field.key] ?? "")) patch[field.key] = value;
      }
    }
    return patch;
  };
  const patch = buildPatch();
  const hasChanges = Object.keys(patch).length > 0;

  const validate = (): Record<string, string> => {
    const next: Record<string, string> = {};
    for (const field of def.fields) {
      const value = field.secret
        ? (secretDrafts[field.key] ?? "").trim()
        : (draft[field.key] ?? "").trim();
      // A required secret is satisfied by an already-stored value; a blank input
      // means "keep it", not "clear it".
      const required = field.required && !(field.secret && secretHasValue(field.key));
      if (required && !value) next[field.key] = t("required");
    }
    return next;
  };

  const handleSave = async () => {
    const nextErrors = validate();
    setErrors(nextErrors);
    const firstInvalid = def.fields.find((field) => nextErrors[field.key]);
    if (firstInvalid) {
      inputRefs.current[firstInvalid.key]?.focus();
      return;
    }
    if (!hasChanges) return;
    try {
      await onSave(patch);
      // The stored secret now has a value; drop the entered one from state.
      setSecretDrafts({});
    } catch {
      // The parent mutation reports the failure through a toast.
    }
  };

  const visibleEntities = def.remoteEntities.slice(0, 8);
  const hiddenEntityCount = Math.max(0, def.remoteEntities.length - visibleEntities.length);

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <ProviderHeaderCard
        provider={provider}
        def={def}
        canUpdate={canUpdate}
        saving={saving}
        onToggleEnabled={onToggleEnabled}
      />

      <SourcePrincipalPanel key={scopeKey} providerId={provider.id} />

      <FormSection title={t("inventory.sync.connectionSettings")} description={t("inventory.sync.connectionSettingsDescription")}>
        <div className="flex flex-col gap-3">
          {def.fields.map((field) => {
            const inputId = `sync-provider-field-${provider.id}-${field.key}`;
            const errorId = `${inputId}-error`;
            return (
              <ProviderConfigField
                key={field.key}
                inputId={inputId}
                errorId={errorId}
                field={field}
                error={errors[field.key]}
                canUpdate={canUpdate}
                draftValue={draft[field.key] ?? ""}
                secretValue={secretDrafts[field.key] ?? ""}
                revealed={revealed[field.key] ?? false}
                hasStoredSecret={field.secret === true && secretHasValue(field.key)}
                onDraftChange={(value) => setDraft((prev) => ({ ...prev, [field.key]: value }))}
                onSecretChange={(value) => setSecretDrafts((prev) => ({ ...prev, [field.key]: value }))}
                onToggleReveal={() => setRevealed((prev) => ({ ...prev, [field.key]: !prev[field.key] }))}
                inputRef={(node) => { inputRefs.current[field.key] = node; }}
              />
            );
          })}
        </div>
        <div className="flex flex-wrap items-center gap-2 border-t border-border pt-2">
          {canUpdate && (
            <Button
              type="button"
              size="sm"
              className="h-9 min-w-[7rem] flex-1 gap-1.5 text-sm"
              disabled={saving || !hasChanges}
              onClick={handleSave}
            >
              {saving ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Save className="h-3.5 w-3.5" />}
              {t("save")}
            </Button>
          )}
          {canExecute && <SyncConnectionCheck key={scopeKey} providerId={provider.id} canExecute={canExecute} />}
          <Button size="icon" variant="outline" className="size-9" onClick={onRefresh} aria-label={t("refresh")}>
            <RefreshCw className="h-3.5 w-3.5" />
          </Button>
        </div>
      </FormSection>

      <RunSyncCard
        providerId={provider.id}
        canExecute={canExecute}
        mappingConfigsPending={mappingConfigsQuery.isPending}
        mappingConfigsError={mappingConfigsQuery.isError}
        onRetryMappingConfigs={() => { void mappingConfigsQuery.refetch(); }}
        mappingConfigsEmpty={mappingConfigs.length === 0}
        mappingItems={mappingItems}
        mappingRef={mappingRef}
        onMappingRefChange={setMappingRef}
        hasSelectedMapping={selectedMapping != null}
        selectedMappingRunnable={selectedMappingRunnable}
        hasRunnableMapping={hasRunnableMapping}
        running={running}
        onRunSync={onRunSync}
      />

      <FormSection title={t("inventory.sync.sourceEntities")} description={t("inventory.sync.sourceEntitiesDescription")}>
        <div className="flex flex-wrap gap-1.5">
          {visibleEntities.map((entity) => (
            <span key={entity} className="rounded border border-border bg-muted px-1.5 py-0.5 font-mono text-xs text-muted-foreground">
              {entity}
            </span>
          ))}
          {hiddenEntityCount > 0 ? (
            <span className="rounded border border-border bg-muted px-1.5 py-0.5 text-xs text-muted-foreground">
              {t("inventory.sync.moreEntities", { count: hiddenEntityCount })}
            </span>
          ) : null}
        </div>
      </FormSection>

      {canDelete && (
        <FormSection title={t("inventory.sync.dangerZone")} description={t("inventory.sync.dangerZoneDescription")}>
          <Button size="sm" variant="destructive" className="h-9 w-full gap-1.5 text-sm" onClick={onDelete}>
            <Trash2 className="h-3.5 w-3.5" /> {t("remove")}
          </Button>
        </FormSection>
      )}
    </div>
  );
};

function SourcePrincipalPanel({ providerId }: { providerId: string }) {
  const { t } = useTranslation();
  const permissions = usePermissions();
  const { can, userId, scopeKey } = permissions;
  const qc = useQueryClient();
  const [confirmOpen, setConfirmOpen] = useState(false);
  const revokeButton = useRef<HTMLButtonElement>(null);
  const queryKey = ["sync", "source-principal", scopeKey, providerId] as const;
  const enabled = !!userId && can("READ", "INVENTORY") && can("READ", "SERVICE_PRINCIPAL");
  const query = useQuery({
    queryKey,
    queryFn: () => getSourcePrincipal(providerId),
    enabled,
    retry: false,
  });
  const mutation = useMutation({
    mutationFn: (status: SourceServicePrincipal["status"]) => updateSourcePrincipal(providerId, { status }),
    onMutate: () => qc.cancelQueries({ queryKey, exact: true }),
    onSuccess: (data) => { qc.setQueryData(queryKey, data); },
    onError: (error) => {
      if (error instanceof ApiError && [403, 404, 409].includes(error.status)) {
        void qc.invalidateQueries({ queryKey, exact: true });
      }
    },
  });
  if (!enabled) return null;
  const principal = query.isError ? undefined : query.data;
  const denied = query.error instanceof ApiError && query.error.status === 403;
  const status = principal?.status;
  return (
    <FormSection
      title={t("inventory.sync.principalTitle")}
      description={t("inventory.sync.principalDescription")}
      action={status && (
        <span aria-live="polite">
          <StatusChip
            status={status === "active" ? "positive" : status === "disabled" ? "warning" : "negative"}
            label={t(`inventory.sync.principalStatus.${status}`)}
          />
        </span>
      )}
    >
      {query.isPending ? <p role="status">{t("inventory.sync.principalLoading")}</p> : query.isError ? (
        <p role="alert">{t(denied ? "inventory.sync.principalDenied" : "inventory.sync.principalLoadFailed")}</p>
      ) : principal && (
        <>
          <DefinitionGrid singleColumn fields={[
            { label: t("inventory.sync.principalId"), value: principal.service_principal_id },
            { label: t("inventory.sync.principalDomain"), value: principal.domain_id },
          ]} />
          {surfaceAccess.accessRules(permissions) && <Link className="text-sm text-primary underline" to={ACCESS_CONTROL_ROUTE}>{t("inventory.sync.principalPolicies")}</Link>}
          {principal.can_update && status !== "revoked" && (
            <div className="flex flex-wrap gap-2">
              <Button type="button" size="lg" variant="outline" disabled={mutation.isPending} onClick={() => mutation.mutate(status === "active" ? "disabled" : "active")}>
                {t(status === "active" ? "inventory.sync.principalPause" : "inventory.sync.principalResume")}
              </Button>
              <Button ref={revokeButton} type="button" size="lg" variant="destructive" disabled={mutation.isPending} onClick={() => setConfirmOpen(true)}>{t("inventory.sync.principalRevoke")}</Button>
            </div>
          )}
          {mutation.isError && <p role="alert">{t("inventory.sync.principalUpdateFailed")}</p>}
          <ConfirmDeleteDialog open={confirmOpen} onOpenChange={setConfirmOpen}
            title={t("inventory.sync.principalRevokeTitle")} description={t("inventory.sync.principalRevokeDescription")}
            cancelLabel={t("cancel")} confirmLabel={t("inventory.sync.principalRevoke")}
            onCloseAutoFocus={(event) => {
              if (revokeButton.current && !revokeButton.current.disabled) {
                event.preventDefault();
                revokeButton.current.focus();
              }
            }}
            confirmProps={{ onClick: () => mutation.mutate("revoked"), disabled: mutation.isPending }} />
        </>
      )}
    </FormSection>
  );
}

/* ── Provider Header ── */
const ProviderHeaderCard = ({
  provider,
  def,
  canUpdate,
  saving,
  onToggleEnabled,
}: {
  provider: SyncProvider;
  def: ProviderDef;
  canUpdate: boolean;
  saving: boolean;
  onToggleEnabled: (enabled: boolean) => void;
}) => {
  const { t } = useTranslation();
  return (
    <FormSection title={t("inventory.sync.inspectorTitle")}>
      <div className="flex flex-col gap-4">
        <div className="flex items-start gap-3">
          <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-md border border-border bg-primary/10">
            <def.icon className={cn("h-5 w-5", def.color)} />
          </div>
          <div className="min-w-0 flex-1">
            <h3 className="truncate text-sm font-semibold leading-tight text-foreground">
              {provider.name}
            </h3>
            <p className="mt-1 line-clamp-2 text-xs leading-relaxed text-muted-foreground">
              {def.description}
            </p>
          </div>
          <EnabledBadge enabled={provider.enabled} />
        </div>

        <DefinitionGrid fields={[
          { label: t("inventory.sync.providerType"), value: def.name },
          { label: t("enabled"), value: (
              <div className="flex items-center justify-between gap-2">
                <span>{provider.enabled ? t("enabled") : t("disabled")}</span>
                {canUpdate && (
                  <Switch
                    checked={provider.enabled}
                    disabled={saving}
                    onCheckedChange={onToggleEnabled}
                    aria-label={t("inventory.sync.toggleProvider")}
                  />
                )}
              </div>
            ) },
        ]} />
      </div>
    </FormSection>
  );
};

/* ── Provider Connection Field ── */
interface ProviderConfigFieldProps {
  inputId: string;
  errorId: string;
  field: ProviderDef["fields"][number];
  error?: string;
  canUpdate: boolean;
  draftValue: string;
  secretValue: string;
  revealed: boolean;
  hasStoredSecret: boolean;
  onDraftChange: (value: string) => void;
  onSecretChange: (value: string) => void;
  onToggleReveal: () => void;
  inputRef: (node: HTMLInputElement | null) => void;
}

const ProviderSecretInput = ({
  inputId, errorId, field, error, canUpdate, secretValue, revealed,
  hasStoredSecret, onSecretChange, onToggleReveal, inputRef,
}: Omit<ProviderConfigFieldProps, "draftValue" | "onDraftChange">) => {
  const { t } = useTranslation();
  return (
    <div className="flex gap-1">
      <Input
        id={inputId}
        ref={inputRef}
        type={revealed ? "text" : "password"}
        className="h-9 min-w-0 flex-1 border-border text-sm"
        value={secretValue}
        onChange={(e) => onSecretChange(e.target.value)}
        placeholder={hasStoredSecret ? t("inventory.sync.secretKeepPlaceholder") : field.placeholder}
        autoComplete="new-password"
        readOnly={!canUpdate}
        aria-invalid={error ? true : undefined}
        aria-describedby={error ? errorId : undefined}
      />
      {secretValue.length > 0 && (
        <Button
          type="button"
          variant="outline"
          size="icon"
          className="size-9"
          aria-label={revealed ? t("inventory.sync.hideSecret") : t("inventory.sync.showSecret")}
          aria-pressed={revealed}
          onClick={onToggleReveal}
        >
          {revealed ? <EyeOff className="h-3.5 w-3.5" /> : <Eye className="h-3.5 w-3.5" />}
        </Button>
      )}
    </div>
  );
};

const ProviderConfigField = ({
  inputId,
  errorId,
  field,
  error,
  canUpdate,
  draftValue,
  secretValue,
  revealed,
  hasStoredSecret,
  onDraftChange,
  onSecretChange,
  onToggleReveal,
  inputRef,
}: ProviderConfigFieldProps) => {
  const { t } = useTranslation();
  return (
    <FormField
      label={field.label}
      htmlFor={inputId}
      required={field.required}
    >
      {field.secret ? (
        <ProviderSecretInput
          inputId={inputId} errorId={errorId} field={field} error={error}
          canUpdate={canUpdate} secretValue={secretValue} revealed={revealed}
          hasStoredSecret={hasStoredSecret} onSecretChange={onSecretChange}
          onToggleReveal={onToggleReveal} inputRef={inputRef}
        />
      ) : (
        <Input
          id={inputId}
          ref={inputRef}
          type={field.inputType ?? "text"}
          className="h-9 border-border text-sm"
          value={draftValue}
          onChange={(e) => onDraftChange(e.target.value)}
          placeholder={field.placeholder}
          autoComplete="off"
          readOnly={!canUpdate}
          aria-invalid={error ? true : undefined}
          aria-describedby={error ? errorId : undefined}
        />
      )}
      {field.secret && (
        <p className="text-xs leading-4 text-muted-foreground">
          {hasStoredSecret ? t("inventory.sync.secretHasValue") : t("inventory.sync.secretMissing")}
        </p>
      )}
      {error && (
        <p id={errorId} className="text-xs text-destructive">{error}</p>
      )}
    </FormField>
  );
};

/* ── Run Sync ── */
const MappingRefHint = ({
  hasRunnableMapping,
  hasSelectedMapping,
  mappingRef,
}: {
  hasRunnableMapping: boolean;
  hasSelectedMapping: boolean;
  mappingRef: string;
}) => {
  const { t } = useTranslation();
  if (!hasRunnableMapping) {
    return <p className="text-xs text-muted-foreground">{t("inventory.sync.runnableConfigurationRequired")}</p>;
  }
  if (hasSelectedMapping) {
    return (
      <p className="text-xs text-muted-foreground">
        {t("inventory.sync.mappingRefHelp", { ref: mappingRef })}
      </p>
    );
  }
  return null;
};

const LatestJobPanel = ({ providerId }: { providerId: string }) => {
  const { t } = useTranslation();
  const location = useLocation();
  const { scopeKey } = usePermissions();
  const query = useQuery(latestSyncJobQuery(providerId, scopeKey));
  const status = query.error instanceof ApiError ? query.error.status : undefined;
  const denied = status === 401 || status === 403;
  return (
    <div className="flex flex-wrap items-center gap-2 border-t border-border pt-2 text-xs text-muted-foreground">
      <span className="font-medium text-foreground">{t("inventory.sync.latestJob")}</span>
      {query.isPending ? t("inventory.sync.latestJobLoading")
        : denied ? t("inventory.sync.sourceDetail.readForbidden")
        : query.isError ? t("inventory.sync.latestJobLoadFailed")
        : query.data ? (
          <Button variant="link" asChild className="h-auto p-0">
            <Link to={syncSourceRunHref(providerId, query.data.id, location)}><SyncRunStatus status={query.data.status} /></Link>
          </Button>
        ) : t("inventory.sync.latestJobNone")}
    </div>
  );
};

const RunSyncCard = ({
  providerId,
  canExecute,
  mappingConfigsPending,
  mappingConfigsError,
  onRetryMappingConfigs,
  mappingConfigsEmpty,
  mappingItems,
  mappingRef,
  onMappingRefChange,
  hasSelectedMapping,
  selectedMappingRunnable,
  hasRunnableMapping,
  running,
  onRunSync,
}: {
  providerId: string;
  canExecute: boolean;
  mappingConfigsPending: boolean;
  mappingConfigsError: boolean;
  onRetryMappingConfigs: () => void;
  mappingConfigsEmpty: boolean;
  mappingItems: SearchableSelectOption[];
  mappingRef: string;
  onMappingRefChange: (value: string) => void;
  hasSelectedMapping: boolean;
  selectedMappingRunnable: boolean;
  hasRunnableMapping: boolean;
  running: boolean;
  onRunSync: (mappingRef: string) => void;
}) => {
  const { t } = useTranslation();
  const { can } = usePermissions();
  let content: React.ReactNode;
  if (!canExecute) {
    content = null;
  } else if (mappingConfigsPending) {
    content = (
      <p className="flex items-center gap-2 text-xs text-muted-foreground">
        <Loader2 className="h-3.5 w-3.5 animate-spin" />
        {t("inventory.sync.mappingConfigurationsLoading")}
      </p>
    );
  } else if (mappingConfigsError) {
    content = (
      <div className="flex flex-col gap-2">
        <p className="text-xs text-destructive">{t("inventory.sync.mappingConfigurationsLoadFailed")}</p>
        <Button size="sm" variant="outline" className="h-9 w-fit gap-1.5 text-sm" onClick={onRetryMappingConfigs}>
          <RefreshCw className="h-3.5 w-3.5" />
          {t("retry")}
        </Button>
      </div>
    );
  } else if (mappingConfigsEmpty) {
    content = (
      <div className="flex flex-col gap-2">
        <p className="text-xs text-muted-foreground">{t("inventory.sync.noMappingConfigurations")}</p>
        {can("CREATE", "INVENTORY") && <Button asChild size="sm" variant="outline" className="h-9 w-fit gap-1.5 text-sm">
          <Link to={`/inventory/sync/${providerId}/mappings/new`}>
            <Plus className="h-3.5 w-3.5" />
            {t("inventory.sync.createMappingConfiguration")}
          </Link>
        </Button>}
      </div>
    );
  } else {
    content = (
      <div className="flex flex-col gap-2">
        <div className="flex flex-col gap-1">
          <span className="text-xs font-medium text-muted-foreground">
            {t("inventory.sync.mappingConfiguration")}
          </span>
          <SearchableSelect
            id={`sync-run-mapping-${providerId}`}
            aria-label={t("inventory.sync.mappingConfiguration")}
            items={mappingItems}
            value={mappingRef}
            onValueChange={onMappingRefChange}
            placeholder={t("inventory.sync.selectMappingConfiguration")}
            searchPlaceholder={t("inventory.sync.searchMappingConfiguration")}
            emptyText={t("inventory.sync.noMappingConfigurations")}
          />
        </div>
        <Button
          size="sm"
          className="h-9 w-fit gap-1.5 text-sm"
          disabled={!selectedMappingRunnable || running}
          onClick={() => { if (selectedMappingRunnable) onRunSync(mappingRef); }}
        >
          {running ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Play className="h-3.5 w-3.5" />}
          {t("inventory.sync.syncNow")}
        </Button>
        <MappingRefHint
          hasRunnableMapping={hasRunnableMapping}
          hasSelectedMapping={hasSelectedMapping}
          mappingRef={mappingRef}
        />
      </div>
    );
  }

  return (
    <FormSection title={t("inventory.sync.runSync")} description={t("inventory.sync.runSyncDescription")}>
      {content}
      <LatestJobPanel providerId={providerId} />
    </FormSection>
  );
};

/* ── Add Provider Editor ── */
const SyncProviderEditor = ({ open, onOpenChange, onAdd }: {
  open: boolean; onOpenChange: (v: boolean) => void;
  onAdd: (providerId: string, name: string, config: Record<string, string>) => void;
}) => {
  const { t } = useTranslation();
  const providerDefs = useProviders();
  const [step, setStep] = useState<"select" | "configure">("select");
  const [selectedProvider, setSelectedProvider] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [config, setConfig] = useState<Record<string, string>>({});
  const [showSecrets, setShowSecrets] = useState<Record<string, boolean>>({});

  const def = providerDefs.find(d => d.id === selectedProvider);
  const reset = () => { setStep("select"); setSelectedProvider(null); setName(""); setConfig({}); };

  return (
    <EntityEditorHost
      open={open}
      onOpenChange={v => { if (!v) { reset(); } onOpenChange(v); }}
      title={<span className="flex items-center gap-2">
        <Plug className="h-4 w-4 text-primary" />
        {step === "select" ? t("inventory.sync.chooseProvider") : t("inventory.sync.configure", { name: def?.name ?? "" })}
      </span>}
      description={t("inventory.sync.addProviderDescription")}
      footer={
        <>
          {step === "configure" && (
            <Button variant="ghost" size="sm" className="h-9 text-sm" onClick={() => setStep("select")}>← {t("back")}</Button>
          )}
          <div className="flex-1" />
          <Button data-editor-cancel variant="outline" size="sm" className="h-9 text-sm" onClick={() => { reset(); onOpenChange(false); }}>{t("cancel")}</Button>
          {step === "configure" && (
            <Button size="sm" className="h-9 text-sm gap-1" disabled={!name.trim()}
              onClick={() => { onAdd(selectedProvider!, name, config); reset(); }}>
              <Plus className="h-3 w-3" /> {t("inventory.sync.addProvider")}
            </Button>
          )}
        </>
      }
    >
      <div className="min-w-0">
      {step === "select" ? (
          <div className="grid gap-2">
            {providerDefs.map(p => (
              <Button variant="ghost" type="button" key={p.id} onClick={() => { setSelectedProvider(p.id); setStep("configure"); setName(`${p.name} ${t("inventory.sync.instanceSuffix")}`); }}
                className="h-auto w-full justify-start gap-3 whitespace-normal rounded-lg border border-border p-3 text-left transition-colors hover:border-primary hover:bg-accent group">
                <div className="size-10 shrink-0 rounded-lg surface-inset flex items-center justify-center">
                  <p.icon className={cn("h-5 w-5", p.color)} />
                </div>
                <div className="flex-1">
                  <div className="text-sm font-medium text-foreground">{p.name}</div>
                  <div className="text-xs text-muted-foreground">{p.description}</div>
                </div>
                <ChevronRight className="h-4 w-4 text-muted-foreground group-hover:text-foreground transition-colors" />
              </Button>
            ))}
          </div>
        ) : def ? (
          <div className="space-y-3">
            <FormField label={t("inventory.sync.displayName")} htmlFor="sync-provider-new-name" required>
              <Input id="sync-provider-new-name" className="h-9 text-sm border-border" value={name} onChange={e => setName(e.target.value)} autoComplete="off" />
            </FormField>
            {def.fields.map(f => {
              const inputId = `sync-provider-new-${f.key}`;
              return (
                <FormField key={f.key} label={f.label} htmlFor={inputId} required={f.required}>
                  {f.secret ? (
                    <div className="flex gap-1">
                      <Input id={inputId} type={showSecrets[f.key] ? "text" : "password"} className="h-9 text-sm flex-1 border-border"
                        value={config[f.key] ?? ""} onChange={e => setConfig(p => ({ ...p, [f.key]: e.target.value }))} placeholder={f.placeholder} autoComplete="new-password" />
                      <Button
                        variant="outline"
                        size="icon"
                        className="size-9"
                        aria-label={showSecrets[f.key] ? t("inventory.sync.hideSecret") : t("inventory.sync.showSecret")}
                        aria-pressed={!!showSecrets[f.key]}
                        onClick={() => setShowSecrets(p => ({ ...p, [f.key]: !p[f.key] }))}
                      >
                        {showSecrets[f.key] ? <EyeOff className="h-3 w-3" /> : <Eye className="h-3 w-3" />}
                      </Button>
                    </div>
                  ) : (
                    <Input id={inputId} type={f.inputType ?? "text"} className="h-9 text-sm border-border" value={config[f.key] ?? ""}
                      onChange={e => setConfig(p => ({ ...p, [f.key]: e.target.value }))} placeholder={f.placeholder} autoComplete="off" />
                  )}
                </FormField>
              );
            })}
          </div>
        ) : null}
      </div>
    </EntityEditorHost>
  );
};

/* ── Shared ── */
// The only provider state the API returns is `is_enabled`. There is no
// transport status until the backend last-job API exists, so the inspector
// shows the truthful configured state instead of a fabricated one.
const EnabledBadge = ({ enabled }: { enabled: boolean }) => {
  const { t } = useTranslation();
  return (
    <div className="flex items-center gap-1.5">
      <span
        aria-hidden="true"
        className={cn("h-1.5 w-1.5 rounded-full", enabled ? "bg-status-positive" : "bg-muted-foreground/50")}
      />
      <span className="text-xs text-muted-foreground">{enabled ? t("enabled") : t("disabled")}</span>
    </div>
  );
};

export default SyncPage;
