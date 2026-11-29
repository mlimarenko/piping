import { useMemo, useState, type FormEvent } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { AlertCircle, BookmarkCheck, Plus, Trash2 } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Button } from "@/shared/ui-primitives/button";
import { Badge } from "@/shared/ui-primitives/badge";
import type { InventoryListUrlState } from "@/features/inventory/inventoryListUrlState";
import {
  createSavedFilter,
  deleteSavedFilter,
  listSavedFilters,
  listUrlStateToQueryAst,
  queryAstToListUrlState,
  type SavedFilter,
  type SavedFilterQueryAst,
} from "@/features/inventory/savedFilters";

interface SavedFiltersBarProps {
  /** Canonical content type token (e.g. `dcim.device`, `inventory.dataflow`). */
  objectType: string;
  /** Current URL-owned list query state (for standard inventory list tables). */
  urlState?: InventoryListUrlState;
  /** Allowed filter field keys for this entity so deleted fields are flagged. */
  allowedFilterFields?: ReadonlySet<string>;
  /** Apply a validated AST patch to the URL-owned query state (resets selection). */
  onApplyUrlState?: (patch: Partial<InventoryListUrlState>) => void;
  /** Optional custom AST builder for non-table surfaces sharing this owner (e.g. Dataflow). */
  buildQueryAst?: () => SavedFilterQueryAst;
  /** Optional custom applier for non-table surfaces; returns an optional warning string. */
  onApplyFilter?: (filter: SavedFilter) => string | null | void;
}

export default function SavedFiltersBar({
  objectType,
  urlState,
  allowedFilterFields,
  onApplyUrlState,
  buildQueryAst,
  onApplyFilter,
}: SavedFiltersBarProps) {
  const { t } = useTranslation();
  const { can, userId } = usePermissions();
  const queryClient = useQueryClient();
  const [selectedId, setSelectedId] = useState<string>("");
  const [creating, setCreating] = useState(false);
  const [draftName, setDraftName] = useState("");
  const [draftVisibility, setDraftVisibility] = useState<"private" | "shared">("private");
  const [feedbackError, setFeedbackError] = useState<string | null>(null);
  const [validationWarning, setValidationWarning] = useState<string | null>(null);

  const canRead = can("READ", "INVENTORY");
  const canShare = can("UPDATE", "INVENTORY");

  const filtersQuery = useQuery({
    queryKey: ["inventory", "saved-filters", objectType],
    queryFn: ({ signal }) => listSavedFilters({ object_type: objectType }, signal),
    enabled: canRead && Boolean(objectType),
  });

  const items = useMemo(() => filtersQuery.data?.items ?? [], [filtersQuery.data]);
  const selectedFilter = useMemo(
    () => items.find((item) => item.id === selectedId) ?? null,
    [items, selectedId],
  );

  const createMutation = useMutation({
    mutationFn: async () =>
      createSavedFilter({
        name: draftName.trim(),
        object_types: [objectType],
        visibility: draftVisibility,
        query_ast: buildQueryAst
          ? buildQueryAst()
          : listUrlStateToQueryAst(
              urlState ?? { search: "", page: 0, sort: null, columnFilters: {} },
            ),
      }),
    onSuccess: async (created) => {
      setCreating(false);
      setDraftName("");
      setFeedbackError(null);
      setSelectedId(created.id);
      await queryClient.invalidateQueries({ queryKey: ["inventory", "saved-filters", objectType] });
    },
    onError: (err) => {
      setFeedbackError(
        err instanceof Error && err.message.trim()
          ? err.message
          : t("inventory.savedFilters.saveError"),
      );
    },
  });

  const deleteMutation = useMutation({
    mutationFn: (id: string) => deleteSavedFilter(id),
    onSuccess: async () => {
      setSelectedId("");
      setFeedbackError(null);
      setValidationWarning(null);
      await queryClient.invalidateQueries({ queryKey: ["inventory", "saved-filters", objectType] });
    },
    onError: (err) => {
      setFeedbackError(
        err instanceof Error && err.message.trim()
          ? err.message
          : t("inventory.savedFilters.deleteError"),
      );
    },
  });

  if (!canRead || !objectType) return null;

  const canDeleteSelected =
    selectedFilter !== null &&
    (selectedFilter.owner_user_id === userId ||
      (selectedFilter.visibility === "shared" && canShare));

  const handleSelect = (id: string) => {
    setSelectedId(id);
    setFeedbackError(null);
    setValidationWarning(null);
    if (!id) return;
    const chosen: SavedFilter | undefined = items.find((item) => item.id === id);
    if (!chosen) return;

    const serverIssues = chosen.validation_issues ?? [];
    if (onApplyFilter) {
      if (serverIssues.length > 0) {
        setValidationWarning(
          t("inventory.savedFilters.invalidAstWarning", {
            details: serverIssues.map((issue) => `${issue.field}: ${issue.message}`).join("; "),
          }),
        );
        return;
      }
      const warning = onApplyFilter(chosen);
      if (warning) setValidationWarning(warning);
      return;
    }

    const converted = queryAstToListUrlState(chosen.query_ast, allowedFilterFields);
    if (!converted.valid || serverIssues.length > 0) {
      const messages = [
        ...serverIssues.map((issue) => `${issue.field}: ${issue.message}`),
        ...converted.invalidIssues,
      ];
      setValidationWarning(
        t("inventory.savedFilters.invalidAstWarning", {
          details: messages.join("; "),
        }),
      );
      return;
    }

    if (converted.missingFields.length > 0) {
      setValidationWarning(
        t("inventory.savedFilters.missingFieldsWarning", {
          fields: converted.missingFields.join(", "),
        }),
      );
    }

    onApplyUrlState?.(converted.patch);
  };

  const handleCreateSubmit = (event: FormEvent) => {
    event.preventDefault();
    if (!draftName.trim() || createMutation.isPending) return;
    setFeedbackError(null);
    createMutation.mutate();
  };

  return (
    <div
      className="flex flex-wrap items-center gap-2 text-xs"
      data-testid="inventory-saved-filters"
    >
      <label className="inline-flex items-center gap-1.5">
        <BookmarkCheck className="h-3.5 w-3.5 text-muted-foreground" />
        <span className="sr-only">{t("inventory.savedFilters.selectLabel")}</span>
        <select
          aria-label={t("inventory.savedFilters.selectLabel")}
          value={selectedId}
          onChange={(e) => handleSelect(e.target.value)}
          className="h-8 rounded-md border border-input bg-background px-2 text-xs"
        >
          <option value="">{t("inventory.savedFilters.placeholder")}</option>
          {items.map((item) => (
            <option key={item.id} value={item.id}>
              {item.name} ({item.visibility === "shared"
                ? t("inventory.savedFilters.visibilityShared")
                : t("inventory.savedFilters.visibilityPrivate")})
            </option>
          ))}
        </select>
      </label>

      {selectedFilter && (
        <Badge variant="outline" className="h-6 text-[11px]">
          {selectedFilter.visibility === "shared"
            ? t("inventory.savedFilters.visibilityShared")
            : t("inventory.savedFilters.visibilityPrivate")}
        </Badge>
      )}

      {canDeleteSelected && selectedFilter && (
        <Button
          type="button"
          size="sm"
          variant="outline"
          aria-label={t("inventory.savedFilters.deleteLabel", { name: selectedFilter.name })}
          disabled={deleteMutation.isPending}
          onClick={() => deleteMutation.mutate(selectedFilter.id)}
        >
          <Trash2 className="h-3.5 w-3.5" />
        </Button>
      )}

      {!creating ? (
        <Button
          type="button"
          size="sm"
          variant="outline"
          onClick={() => {
            setCreating(true);
            setFeedbackError(null);
          }}
        >
          <Plus className="h-3.5 w-3.5" />
          {t("inventory.savedFilters.saveCurrent")}
        </Button>
      ) : (
        <form
          onSubmit={handleCreateSubmit}
          aria-label={t("inventory.savedFilters.createFormLabel")}
          className="flex flex-wrap items-center gap-1.5 rounded-md border border-border bg-muted/30 px-2 py-1"
        >
          <input
            type="text"
            aria-label={t("inventory.savedFilters.nameLabel")}
            placeholder={t("inventory.savedFilters.namePlaceholder")}
            value={draftName}
            onChange={(e) => setDraftName(e.target.value)}
            maxLength={120}
            className="h-7 w-40 rounded border border-input bg-background px-2 text-xs"
          />
          {canShare && (
            <select
              aria-label={t("inventory.savedFilters.visibilityLabel")}
              value={draftVisibility}
              onChange={(e) =>
                setDraftVisibility(e.target.value === "shared" ? "shared" : "private")
              }
              className="h-7 rounded border border-input bg-background px-1.5 text-xs"
            >
              <option value="private">{t("inventory.savedFilters.visibilityPrivate")}</option>
              <option value="shared">{t("inventory.savedFilters.visibilityShared")}</option>
            </select>
          )}
          <Button
            type="submit"
            size="sm"
            disabled={!draftName.trim() || createMutation.isPending}
          >
            {t("save")}
          </Button>
          <Button
            type="button"
            size="sm"
            variant="ghost"
            disabled={createMutation.isPending}
            onClick={() => {
              setCreating(false);
              setDraftName("");
            }}
          >
            {t("cancel")}
          </Button>
        </form>
      )}

      {validationWarning && (
        <span
          role="alert"
          className="inline-flex items-center gap-1 rounded border border-amber-500/40 bg-amber-500/10 px-2 py-1 text-amber-900 dark:text-amber-200"
        >
          <AlertCircle className="h-3.5 w-3.5 shrink-0" />
          <span>{validationWarning}</span>
        </span>
      )}

      {feedbackError && (
        <span role="alert" className="inline-flex items-center gap-1 text-status-negative">
          <AlertCircle className="h-3.5 w-3.5 shrink-0" />
          <span>{feedbackError}</span>
        </span>
      )}
    </div>
  );
}
