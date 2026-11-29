import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useApiMutation } from "@/shared/api/hooks";
import { usePermissions } from "@/shared/auth/permissionsContext";
import {
  createContext as apiCreateContext,
  deleteContext as apiDeleteContext,
  listContexts as apiListContexts,
  updateContext as apiUpdateContext,
} from "@/features/inventory/config-contexts-api";
import type { ApiError } from "@/shared/api/client";
import type { ConfigContext } from "@/shared/api/types";
import { notify } from "@/shared/lib/notifications";
import { inspectJsonObject } from "@/shared/lib/jsonDiagnostic";
import { serializeStructured } from "@/shared/lib/structuredFormat";
import {
  CONFIG_CONTEXT_FORMATS,
  DEFAULT_CONFIG_CONTEXT_FORMAT,
  type ConfigContextFormat,
} from "@/shared/settings/registry";
import FormSection from "@/shared/ui-shared/FormSection";
import { PageActions } from "@/shared/ui-shared/PageChrome";
import RowActions from "@/shared/ui-shared/RowActions";
import { useInventoryRowActionFocus } from "./useInventoryRowActionFocus";
import { DropdownMenuItem } from "@/shared/ui-primitives/dropdown-menu";
import StatusChip from "@/shared/ui-shared/StatusChip";
import EmptyState from "@/shared/ui-shared/EmptyState";
import SearchInput from "@/shared/ui-shared/SearchInput";
import DataTable, {
  type Column,
  type DataTableSortState,
} from "@/shared/ui-shared/DataTable";
import { boolFilterOptions } from "@/shared/ui-shared/dataTableLocal";
import FormField from "@/shared/ui-shared/FormField";
import {
  sanitizeDataTableColumnFilters,
  sanitizeDataTableSortState,
  updateDataTableColumnFilters,
} from "@/shared/ui-shared/tableState";
import {
  buildConfigContextsFilterParams,
  CONFIG_CONTEXTS_TABLE_CONFIG,
  configContextsSortParam,
} from "@/features/inventory/configContextsTableConfig";
import EntityEditorHost from "@/shared/ui-shared/EntityEditorHost";
import ConfigContextScopeBindings from "@/features/inventory/components/config-contexts/ConfigContextScopeBindings";
import CodeEditor from "@/shared/ui-shared/CodeEditor";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { Switch } from "@/shared/ui-primitives/switch";
import { Label } from "@/shared/ui-primitives/label";
import { cn } from "@/shared/lib/utils";
import {
  Plus, Trash2, Layers, AlertCircle, CheckCircle2, Pencil, Download,
} from "lucide-react";
import {
  AlertDialog, AlertDialogAction, AlertDialogCancel,
  AlertDialogContent, AlertDialogDescription, AlertDialogFooter,
  AlertDialogHeader, AlertDialogTitle,
} from "@/shared/ui-primitives/alert-dialog";

/* ── Types ── */
/** A blank draft for the create dialog. New contexts start inactive so the
 *  unbound scope assignments are never applied implicitly as global. */
const EMPTY_DRAFT: Omit<ConfigContext, "id"> = {
  name: "",
  description: "",
  weight: 1000,
  active: false,
  data: "{\n  \n}",
};

/** Try to parse and prettify JSON; returns null on invalid JSON. */
function tryPrettyJson(raw: string): string | null {
  const { valid, parsed } = inspectJsonObject(raw);
  return valid && parsed ? JSON.stringify(parsed, null, 2) : null;
}

const ConfigContexts = () => {
  const { triggerProps, restoreFocus } = useInventoryRowActionFocus();
  const { t } = useTranslation();
  const qc = useQueryClient();

  const [searchQuery, setSearchQuery] = useState("");
  const [sortState, setSortState] = useState<DataTableSortState | null>(null);
  const [columnFilters, setColumnFilters] = useState<Record<string, string[]>>({});
  const sanitizedSortState = useMemo(
    () => sanitizeDataTableSortState(sortState, CONFIG_CONTEXTS_TABLE_CONFIG.sortKeys),
    [sortState],
  );
  const sanitizedColumnFilters = useMemo(
    () =>
      sanitizeDataTableColumnFilters(
        columnFilters,
        CONFIG_CONTEXTS_TABLE_CONFIG.filterColumns.map((column) => column.colKey),
      ),
    [columnFilters],
  );
  const filterParams = useMemo(
    () => buildConfigContextsFilterParams(sanitizedColumnFilters),
    [sanitizedColumnFilters],
  );
  const contextsQuery = useQuery({
    queryKey: ["config-contexts", "list", { searchQuery, sortState, filterParams }],
    queryFn: () =>
      apiListContexts({
        limit: 1000,
        offset: 0,
        name: searchQuery.trim() || undefined,
        isActive: filterParams.is_active,
        sort: configContextsSortParam(sanitizedSortState?.key),
        order: sanitizedSortState?.dir,
      }),
  });
  const contexts = useMemo(() => contextsQuery.data?.items ?? [], [contextsQuery.data]);
  // `null` = closed; `{ id: undefined }` is never used — `editing` carries the
  // full row when editing and `undefined` when creating, while `dialogOpen`
  // gates visibility so the form keeps its draft during the close animation.
  const [dialogOpen, setDialogOpen] = useState(false);
  const [editing, setEditing] = useState<ConfigContext | undefined>(undefined);
  const [deleteTarget, setDeleteTarget] = useState<ConfigContext | null>(null);
  const [saveError, setSaveError] = useState("");

  // View-but-not-edit: a user with READ but not the mutating capability sees the
  // list read-only — create/edit/delete affordances are hidden, not 403-on-click.
  const { can } = usePermissions();
  const canCreate = can("CREATE", "CONFIG_CONTEXT");
  const canUpdate = can("UPDATE", "CONFIG_CONTEXT");
  const canDelete = can("DELETE", "CONFIG_CONTEXT");

  const invalidate = () => qc.invalidateQueries({ queryKey: ["config-contexts"] });

  const createMutation = useApiMutation({
    mutationFn: (body: Omit<ConfigContext, "id">) => apiCreateContext(body),
    onSuccess: (created) => {
      void invalidate();
      setSaveError("");
      setDialogOpen(false);
      notify("success", t("configContexts.contextCreated", { name: created.name }));
    },
    onError: (err: ApiError) => {
      setSaveError(t("configContexts.saveFailed"));
      notify("error", err.message || t("unknownError"));
    },
  });

  const updateMutation = useApiMutation({
    mutationFn: ({ id, body }: { id: string; body: Partial<ConfigContext> }) =>
      apiUpdateContext(id, body),
    onSuccess: () => {
      void invalidate();
      setSaveError("");
      setDialogOpen(false);
      notify("success", t("configContexts.contextUpdated"));
    },
    onError: (err: ApiError) => {
      setSaveError(t("configContexts.saveFailed"));
      notify("error", err.message || t("unknownError"));
    },
  });

  const deleteMutation = useApiMutation({
    mutationFn: (id: string) => apiDeleteContext(id),
    onSuccess: () => {
      void invalidate();
      notify("success", t("configContexts.contextDeleted"));
    },
    onError: (err: ApiError) => notify("error", err.message || t("unknownError")),
  });

  const openCreate = () => {
    setEditing(undefined);
    setSaveError("");
    setDialogOpen(true);
  };
  const openEdit = (ctx: ConfigContext) => {
    setEditing(ctx);
    setSaveError("");
    setDialogOpen(true);
  };

  const handleColumnFilterChange = (key: string, values: string[]) => {
    setColumnFilters((current) => updateDataTableColumnFilters(current, key, values));
  };

  const columns: Column<ConfigContext>[] = [
    {
      key: "name",
      label: t("name"),
      sortable: true,
      render: (c) => (
        <div className="min-w-0">
          <span className="font-medium text-foreground block truncate">{c.name}</span>
          {c.description && (
            <p className="text-xs text-muted-foreground truncate max-w-[320px] leading-tight mt-0.5">
              {c.description}
            </p>
          )}
        </div>
      ),
    },
    {
      key: "weight",
      label: t("configContexts.weight"),
      sortable: true,
      width: "100px",
      getSortValue: (c) => c.weight,
      render: (c) => (
        <span className="surface-chip rounded px-1.5 py-0.5 text-xs font-mono tabular-nums text-muted-foreground">
          {c.weight}
        </span>
      ),
    },
    {
      key: "status",
      label: t("status"),
      sortable: true,
      filterOptions: boolFilterOptions({
        trueLabel: t("configContexts.active"),
        falseLabel: t("configContexts.inactive"),
      }),
      width: "120px",
      render: (c) => (
        <StatusChip
          status={c.active ? "positive" : "neutral"}
          label={c.active ? t("configContexts.active") : t("configContexts.inactive")}
        />
      ),
    },
    {
      key: "actions",
      label: "",
      excludeFromSettings: true,
      width: "88px",
      render: (c) => canUpdate || canDelete ? (
        <RowActions label={`${t("actions")}: ${c.name}`} {...triggerProps(c.id)}>
          {canUpdate && <DropdownMenuItem onSelect={() => { restoreFocus(); openEdit(c); }}><Pencil className="size-4" />{t("edit")}</DropdownMenuItem>}
          {canDelete && <DropdownMenuItem variant="destructive" onSelect={() => setDeleteTarget(c)}><Trash2 className="size-4" />{t("delete")}</DropdownMenuItem>}
        </RowActions>
      ) : null,
    },
  ];

  const content = (
    <div className="flex min-w-0 flex-col gap-4">
        <PageActions>{canCreate ? (
            <Button size="sm" className="h-9 text-sm gap-1.5" onClick={openCreate}>
              <Plus className="h-3 w-3" /> {t("configContexts.newContext")}
            </Button>
           ) : null}</PageActions>

      <DataTable
        tableId="inventory.config-contexts"
        columns={columns}
        data={contexts}
        getRowKey={(c) => c.id}
        onRowClick={(c) => openEdit(c)}
        loading={contextsQuery.isPending}
        error={contextsQuery.error}
        onRetry={() => contextsQuery.refetch()}
        sortState={sanitizedSortState}
        onSortChange={setSortState}
        columnFilters={sanitizedColumnFilters}
        onColumnFilterChange={handleColumnFilterChange}
        emptyState={
          <EmptyState
            icon={Layers}
            title={searchQuery ? t("configContexts.noResults") : t("configContexts.selectOrCreate")}
            description={searchQuery ? undefined : t("configContexts.emptyHint")}
            actionLabel={searchQuery || !canCreate ? undefined : t("configContexts.newContext")}
            onAction={searchQuery || !canCreate ? undefined : openCreate}
          />
        }
        toolbar={
          <SearchInput
            value={searchQuery}
            onValueChange={setSearchQuery}
            placeholder={t("configContexts.searchContexts")}
          />
        }
      />

      {dialogOpen && (
        <ConfigContextEditor
          open={dialogOpen}
          onOpenChange={(nextOpen) => {
            if (!nextOpen) setSaveError("");
            setDialogOpen(nextOpen);
          }}
          editing={editing}
          saving={createMutation.isPending || updateMutation.isPending}
          saveError={saveError}
          onClearSaveError={() => setSaveError("")}
          onSubmit={(values) => {
            setSaveError("");
            if (editing) {
              updateMutation.mutate({ id: editing.id, body: values });
            } else {
              createMutation.mutate(values);
            }
          }}
        />
      )}

      {deleteTarget && (
        <AlertDialog open={!!deleteTarget} onOpenChange={(o) => { if (!o) setDeleteTarget(null); }}>
          <AlertDialogContent onCloseAutoFocus={event => { event.preventDefault(); restoreFocus(); }}>
            <AlertDialogHeader>
              <AlertDialogTitle>{t("configContexts.deleteTitle")}</AlertDialogTitle>
              <AlertDialogDescription>
                {t("configContexts.deleteConfirm", { name: deleteTarget.name })}
              </AlertDialogDescription>
            </AlertDialogHeader>
            <AlertDialogFooter>
              <AlertDialogCancel>{t("cancel")}</AlertDialogCancel>
              <AlertDialogAction
                className="bg-destructive text-destructive-foreground hover:bg-destructive/90"
                onClick={() => { deleteMutation.mutate(deleteTarget.id); setDeleteTarget(null); }}
              >
                {t("delete")}
              </AlertDialogAction>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>
      )}
    </div>
  );
  return content;
};

/* ── Create / edit form ── */
interface ConfigContextEditorProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  editing?: ConfigContext;
  saving: boolean;
  saveError?: string;
  onClearSaveError?: () => void;
  onSubmit: (values: Omit<ConfigContext, "id">) => void;
}

const ConfigContextEditor = ({
  open,
  onOpenChange,
  editing,
  saving,
  saveError,
  onClearSaveError,
  onSubmit,
}: ConfigContextEditorProps) => {
  const { t } = useTranslation();
  const baseline = editing
    ? { name: editing.name, description: editing.description, weight: editing.weight, active: editing.active, data: editing.data }
    : EMPTY_DRAFT;
  const [draft, setDraft] = useState<Omit<ConfigContext, "id">>(() => ({ ...baseline }));
  const [nameError, setNameError] = useState("");
  const [draftRevision, setDraftRevision] = useState(1);
  const [previewFormat, setPreviewFormat] = useState<ConfigContextFormat>(DEFAULT_CONFIG_CONTEXT_FORMAT);
  const [focusTarget, setFocusTarget] = useState<{ offset: number; token: number } | null>(null);
  const initialInspection = useMemo(() => inspectJsonObject(baseline.data), [baseline.data]);
  const [lastValidSnapshot, setLastValidSnapshot] = useState<{
    revision: number;
    parsed: Record<string, unknown>;
  } | null>(() =>
    initialInspection.valid && initialInspection.parsed
      ? { revision: 1, parsed: initialInspection.parsed }
      : null,
  );
  const dirty =
    draft.name !== baseline.name ||
    draft.description !== baseline.description ||
    draft.weight !== baseline.weight ||
    draft.active !== baseline.active ||
    draft.data !== baseline.data;

  const set = <K extends keyof Omit<ConfigContext, "id">>(key: K, value: Omit<ConfigContext, "id">[K]) => {
    onClearSaveError?.();
    setDraft((prev) => ({ ...prev, [key]: value }));
    if (key === "data") {
      const nextRevision = draftRevision + 1;
      setDraftRevision(nextRevision);
      const nextInspection = inspectJsonObject(String(value));
      if (nextInspection.valid && nextInspection.parsed) {
        setLastValidSnapshot({ revision: nextRevision, parsed: nextInspection.parsed });
      }
    }
  };

  const jsonInspection = useMemo(() => inspectJsonObject(draft.data), [draft.data]);
  const jsonValid = jsonInspection.valid;
  const jsonDiagnostic = jsonInspection.diagnostic;
  const previewSnapshot = jsonValid && jsonInspection.parsed
    ? { revision: draftRevision, parsed: jsonInspection.parsed, stale: false }
    : lastValidSnapshot
      ? { revision: lastValidSnapshot.revision, parsed: lastValidSnapshot.parsed, stale: true }
      : null;
  const previewSerialized = useMemo(
    () => (previewSnapshot ? serializeStructured(previewSnapshot.parsed, previewFormat) : null),
    [previewSnapshot, previewFormat],
  );
  const weightValid = Number.isInteger(draft.weight) && draft.weight >= 0 && draft.weight <= 32767;
  const hasData = draft.data.trim().length > 0 && draft.data.trim() !== "{}";

  const handleFocusError = () => {
    if (!jsonDiagnostic) return;
    setFocusTarget((prev) => ({
      offset: jsonDiagnostic.offset,
      token: (prev?.token ?? 0) + 1,
    }));
  };

  const handleDownloadPreview = () => {
    if (!previewSnapshot || previewSnapshot.stale || !previewSerialized) return;
    const ext = previewSerialized.fellBackToJson ? "json" : previewFormat;
    const baseName = (draft.name.trim() || "config-context")
      .toLowerCase()
      .replace(/[^a-z0-9._-]+/g, "-")
      .replace(/^-+|-+$/g, "") || "config-context";
    const blob = new Blob([previewSerialized.text], { type: "text/plain;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = `${baseName}.${ext}`;
    link.click();
    URL.revokeObjectURL(url);
  };

  const handleSubmit = () => {
    if (!draft.name.trim()) {
      setNameError(t("accessControl.groups.errors.nameRequired"));
      return;
    }
    if (!jsonValid || !weightValid) return;
    onSubmit({ ...draft, name: draft.name.trim() });
  };

  const jsonErrorLabel = jsonDiagnostic
    ? jsonDiagnostic.reason === "not_object"
      ? `${t("configContexts.invalidJson")} (${t("configContexts.invalidJsonLocation", { path: jsonDiagnostic.path, line: jsonDiagnostic.line, column: jsonDiagnostic.column })})`
      : t("configContexts.invalidJsonLocation", { path: jsonDiagnostic.path, line: jsonDiagnostic.line, column: jsonDiagnostic.column })
    : t("configContexts.invalidJson");

  return (
    <EntityEditorHost
      open={open}
      onOpenChange={onOpenChange}
      dirty={dirty}
      saving={saving}
      title={editing ? t("configContexts.editTitle") : t("configContexts.createTitle")}
      description={editing ? t("configContexts.editDescription") : t("configContexts.createDescription")}
      footer={
        <>
          <Button data-editor-cancel variant="outline" onClick={() => onOpenChange(false)}>
            {t("cancel")}
          </Button>
          <Button onClick={handleSubmit} disabled={saving || !jsonValid || !weightValid || !draft.name.trim()}>
            {editing ? t("saveChanges") : t("create")}
          </Button>
        </>
      }
    >
      <div className="flex min-w-0 flex-col gap-4">
        {saveError && (
          <div
            role="alert"
            className="flex items-start gap-2 rounded-md border border-status-negative/40 bg-status-negative/10 px-3 py-2 text-xs text-status-negative"
          >
            <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span>{saveError}</span>
          </div>
        )}
        {/* Name */}
        <FormField label={t("name")} htmlFor="config-context-name" required error={nameError || undefined}>
          <Input
            id="config-context-name"
            className="h-9 text-sm"
            value={draft.name}
            onChange={(e) => { set("name", e.target.value); if (nameError) setNameError(""); }}
            placeholder={t("configContexts.namePlaceholder")}
            maxLength={100}
            autoFocus
          />
        </FormField>

        {/* Description */}
        <FormField label={t("description")} htmlFor="config-context-description">
          <Input
            id="config-context-description"
            className="h-9 text-sm"
            value={draft.description}
            onChange={(e) => set("description", e.target.value)}
            placeholder={t("configContexts.describe")}
            maxLength={255}
          />
        </FormField>

        {/* Weight + active */}
        <div className="grid grid-cols-[120px_1fr] gap-3 items-end">
          <FormField label={t("configContexts.weight")} htmlFor="config-context-weight">
            <Input
              id="config-context-weight"
              type="number"
              inputMode="numeric"
              min={0}
              max={32767}
              step={1}
              className="h-9 text-sm font-mono tabular-nums"
              value={draft.weight}
              onChange={(e) => set("weight", Number(e.target.value) || 0)}
              aria-label={t("configContexts.weight")}
              aria-invalid={!weightValid}
              aria-describedby={!weightValid ? "config-context-weight-error" : undefined}
            />
            {!weightValid && <p id="config-context-weight-error" className="text-xs text-status-negative">{t("configContexts.invalidWeight")}</p>}
          </FormField>
          <div className="flex items-center gap-2 h-9">
            <Switch
              id="config-context-active"
              checked={draft.active}
              onCheckedChange={(v) => set("active", v)}
            />
            <Label htmlFor="config-context-active" className="text-sm cursor-pointer">
              {draft.active ? t("configContexts.active") : t("configContexts.inactive")}
            </Label>
          </div>
        </div>
        <p className="text-xs text-muted-foreground leading-snug">
          {t("configContexts.activeHint")}
        </p>

        {/* JSON data */}
        <FormSection title={t("configContexts.contextData")} action={
            <div className="flex flex-wrap items-center gap-2">
              {!jsonValid ? (
                <button
                  type="button"
                  onClick={handleFocusError}
                  aria-label={`${jsonErrorLabel} — ${t("configContexts.focusError")}`}
                  className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-xs text-status-negative underline-offset-2 hover:underline focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <AlertCircle className="h-3 w-3 shrink-0" />
                  <span>{jsonErrorLabel}</span>
                </button>
              ) : hasData ? (
                <CheckCircle2 className="h-3.5 w-3.5 text-status-positive/60" />
              ) : null}
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="h-9 text-sm text-muted-foreground hover:text-foreground"
                disabled={!jsonValid}
                onClick={() => {
                  const pretty = tryPrettyJson(draft.data);
                  if (pretty !== null) set("data", pretty);
                }}
              >
                {t("configContexts.formatJson")}
              </Button>
            </div>
          }>
          <CodeEditor
            documentId={editing ? `config-context:${editing.id}` : "config-context:new"}
            language="json"
            fileName="context.json"
            minHeight="12.5rem"
            value={draft.data}
            onChange={(value) => set("data", value)}
            onSave={handleSubmit}
            focusTarget={focusTarget}
            aria-label={t("configContexts.contextData")}
            aria-invalid={!jsonValid}
          />
        </FormSection>

        {/* Read-only escaped preview bound to draft revision with explicit stale state */}
        <FormSection
          title={t("configContexts.preview.section")}
          description={t("configContexts.preview.hint")}
          action={
            <div className="flex flex-wrap items-center gap-2">
              <Badge
                variant="outline"
                className={cn(
                  "h-6 font-mono text-xs tabular-nums",
                  previewSnapshot?.stale
                    ? "border-status-warning/40 text-status-warning"
                    : "text-muted-foreground",
                )}
              >
                {t("configContexts.preview.revision", {
                  revision: previewSnapshot?.revision ?? draftRevision,
                })}
              </Badge>
              <div
                role="group"
                aria-label={t("configContexts.rendered.formatLabel")}
                className="inline-flex shrink-0 overflow-hidden rounded-md border border-border"
              >
                {CONFIG_CONTEXT_FORMATS.map((fmt) => {
                  const active = fmt === previewFormat;
                  return (
                    <button
                      key={fmt}
                      type="button"
                      aria-pressed={active}
                      onClick={() => setPreviewFormat(fmt)}
                      className={cn(
                        "min-h-8 px-2 text-xs font-medium uppercase transition-colors",
                        "focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                        active
                          ? "bg-primary/15 text-primary"
                          : "text-muted-foreground hover:bg-accent/20 hover:text-foreground",
                      )}
                    >
                      {fmt}
                    </button>
                  );
                })}
              </div>
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="h-8 gap-1.5 text-xs"
                disabled={!previewSnapshot || previewSnapshot.stale}
                onClick={handleDownloadPreview}
              >
                <Download className="h-3.5 w-3.5" />
                {t("configContexts.preview.download")}
              </Button>
            </div>
          }
        >
          <div className="flex flex-col gap-2">
            {previewSnapshot?.stale && (
              <div
                role="status"
                className="flex items-start gap-2 rounded-md border border-status-warning/40 bg-status-warning/10 px-3 py-2 text-xs text-status-warning"
              >
                <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                <span>
                  {t("configContexts.preview.stale", {
                    previewRevision: previewSnapshot.revision,
                    draftRevision,
                  })}
                </span>
              </div>
            )}
            {previewSerialized ? (
              <>
                <pre
                  data-testid="config-context-preview"
                  data-stale={previewSnapshot?.stale ? "true" : "false"}
                  className={cn(
                    "max-h-[220px] overflow-auto rounded-md border p-2.5 font-mono text-xs leading-relaxed text-foreground",
                    previewSnapshot?.stale
                      ? "border-status-warning/40 bg-status-warning/5 opacity-80"
                      : "border-border bg-background",
                  )}
                >
                  {previewSerialized.text}
                </pre>
                {previewSerialized.fellBackToJson && (
                  <p className="text-xs text-muted-foreground">
                    {t("configContexts.rendered.tomlFallback")}
                  </p>
                )}
              </>
            ) : (
              <p className="rounded-md border border-border bg-accent/10 px-3 py-2 text-xs text-muted-foreground">
                {t("configContexts.preview.empty")}
              </p>
            )}
          </div>
        </FormSection>

        {/* Scope assignments — edit only (bindings need a persisted context id). */}
        {editing && (
          <div className="border-t border-border pt-4">
            <ConfigContextScopeBindings contextId={editing.id} contextActive={editing.active} />
          </div>
        )}
      </div>
    </EntityEditorHost>
  );
};

export default ConfigContexts;
