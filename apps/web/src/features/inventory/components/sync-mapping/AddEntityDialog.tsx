import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQuery } from "@tanstack/react-query";
import { Plus, RefreshCw, Loader2 } from "lucide-react";
import { notify } from "@/shared/lib/notifications";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogFooter,
} from "@/shared/ui-primitives/dialog";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { cn } from "@/shared/lib/utils";
import FormField from "@/shared/ui-shared/FormField";
import FormSelect from "@/shared/ui-shared/FormSelect";
import type { EntityMapping, MappingTarget, SyncDirection } from "@/shared/api/types";
import {
  effectiveOperations,
  getSourceCatalogue,
  isReadable,
  listLocalInventoryResources,
  localInventoryResourcesQueryKey,
  type SourceCatalogue,
  type SourceCatalogueResource,
  type SourceOperation,
} from "@/features/inventory/sync-mapping-api";

interface AddEntityDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  providerId: string;
  target: MappingTarget;
  /** Mapping direction the capability is evaluated for; a pull read never needs a remote write. */
  direction: SyncDirection;
  onAdded: (em: EntityMapping) => boolean;
}

const OPERATION_LABEL_KEY: Record<SourceOperation, string> = {
  read_one: "sync.mapping.operationReadOne",
  read_page: "sync.mapping.operationReadPage",
  create: "sync.mapping.operationCreate",
  update: "sync.mapping.operationUpdate",
  delete: "sync.mapping.operationDelete",
};

/**
 * Adds an entity mapping.
 *
 * Source entities come from the **provider's own source catalogue**
 * (`/providers/{id}/source-catalogue`), which is the only owner of what the
 * provider declares and of the effective capability the server granted for the
 * requested direction. The native `local_inventory` catalogue is read only for
 * the target model list and, when it declares one, the source→target hint;
 * it is never presented as the source of source entities.
 *
 * A remote provider target has no target catalogue, so the affordance is
 * disabled rather than faked.
 */
const AddEntityDialog = ({
  open,
  onOpenChange,
  providerId,
  target,
  direction,
  onAdded,
}: AddEntityDialogProps) => {
  const { t } = useTranslation();
  const { can, scopeKey } = usePermissions();
  const canReadNativeCatalogue = can("READ", "INVENTORY", "entry");
  const isLocalInventory = target.kind === "local_inventory";
  const [sourceEntity, setSourceEntity] = useState("");
  const [targetEntity, setTargetEntity] = useState("");
  const [search, setSearch] = useState("");

  const sourceQuery = useQuery({
    queryKey: ["sync", "source-catalogue", providerId, direction],
    queryFn: () => getSourceCatalogue(providerId, direction),
    enabled: open && isLocalInventory && Boolean(providerId),
  });

  const targetCatalogueQuery = useQuery({
    queryKey: localInventoryResourcesQueryKey(scopeKey),
    queryFn: () => listLocalInventoryResources(),
    enabled: open && isLocalInventory && canReadNativeCatalogue,
  });

  // A retained cache entry after a failed or in-flight refetch is not a current
  // answer: neither the grant nor the target model list may be presented as one.
  type CatalogueState = "loading" | "refreshing" | "error" | "ready";
  const sourceState: CatalogueState = sourceQuery.isPending
    ? "loading"
    : sourceQuery.isError
      ? "error"
      : sourceQuery.isFetching
        ? "refreshing"
        : "ready";
  const targetState: CatalogueState = !canReadNativeCatalogue || targetCatalogueQuery.isError
    ? "error"
    : targetCatalogueQuery.isPending
      ? "loading"
      : targetCatalogueQuery.fetchStatus !== "idle"
        ? "refreshing"
        : "ready";

  const catalogue = sourceState === "ready" ? sourceQuery.data ?? null : null;
  const targetModels = useMemo(() => {
    if (targetState !== "ready") return [];
    const resources = targetCatalogueQuery.data?.resources ?? [];
    const seen = new Set<string>();
    const models: string[] = [];
    for (const resource of resources) {
      if (seen.has(resource.targetEntity)) continue;
      seen.add(resource.targetEntity);
      models.push(resource.targetEntity);
    }
    return models;
  }, [targetState, targetCatalogueQuery.data]);

  const nativeHint = (entity: string): string =>
    targetState !== "ready"
      ? ""
      : (targetCatalogueQuery.data?.resources ?? []).find(
          (resource) => resource.sourceEntity === entity,
        )?.targetEntity ?? "";

  const filtered = useMemo(() => {
    const resources = catalogue?.resources ?? [];
    const needle = search.trim().toLowerCase();
    if (!needle) return resources;
    return resources.filter((resource) => resource.entity.toLowerCase().includes(needle));
  }, [catalogue, search]);

  const selectedResource =
    catalogue?.resources.find((resource) => resource.entity === sourceEntity) ?? null;
  const selectedReadable = catalogue !== null && isReadable(catalogue, sourceEntity);
  // One guard for both the disabled state and the add handler: the source grant
  // must be current, and the chosen model must exist in the current metadata.
  const targetModelCurrent = targetState === "ready" && targetModels.includes(targetEntity);
  const targetModelMissing = targetState === "ready" && targetEntity.length > 0 && !targetModelCurrent;
  const addBlocked =
    !sourceEntity ||
    !targetEntity ||
    !selectedReadable ||
    sourceState !== "ready" ||
    !targetModelCurrent;

  const reset = () => {
    setSourceEntity("");
    setTargetEntity("");
    setSearch("");
  };

  const handleSelect = (resource: SourceCatalogueResource) => {
    setSourceEntity(resource.entity);
    // The hint belongs to the native catalogue; without one the model stays
    // unset and the user must choose it explicitly.
    setTargetEntity(nativeHint(resource.entity));
  };

  const handleAdd = () => {
    if (addBlocked) return;
    const em: EntityMapping = {
      id: `em-${Date.now()}`,
      source_entity: sourceEntity,
      target_entity: targetEntity,
      enabled: true,
      field_mappings: [],
    };
    if (!onAdded(em)) return;
    notify("success", t("sync.mapping.entityAdded", "Entity {{entity}} added.", {
      entity: em.source_entity,
    }));
    reset();
    onOpenChange(false);
  };

  const canAdd = !addBlocked;

  return (
    <Dialog
      open={open}
      onOpenChange={(v) => {
        if (!v) reset();
        onOpenChange(v);
      }}
    >
      <DialogContent className="max-w-md surface border-border" description={t("sync.mapping.addEntityDialogDescription", "Map a source entity to a Piping resource type.")}>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2 text-sm">
            <Plus className="h-4 w-4 text-primary" />
            {t("sync.mapping.addEntityDialogTitle", "Add entity mapping")}
          </DialogTitle>
        </DialogHeader>

        {!isLocalInventory ? (
          <p className="text-xs leading-relaxed text-muted-foreground">
            {t(
              "sync.mapping.localTargetRequired",
              "Entity mapping is available only for the local inventory target.",
            )}
          </p>
        ) : (
          <div className="space-y-3">
            <p className="text-xs leading-relaxed text-muted-foreground">
              {t(
                "sync.mapping.addEntityDialogHelp",
                "Choose the object type from the source system. The target model is filled automatically and can be adjusted before saving.",
              )}
            </p>
            <div>
              <FormField
                label={t("sync.mapping.sourceEntityLabel", "Source entity")}
                htmlFor="sync-mapping-entity-search"
                required
                labelClassName="text-xs font-medium text-muted-foreground"
              >
                <Input
                  id="sync-mapping-entity-search"
                  className="h-9 text-sm border-border mb-1.5"
                  placeholder={t("sync.mapping.searchEntityPlaceholder", "Search entity types…")}
                  value={search}
                  onChange={(e) => setSearch(e.target.value)}
                />
              </FormField>
              <SourceEntityCatalog
                query={sourceQuery}
                state={sourceState}
                catalogue={catalogue}
                filtered={filtered}
                selected={sourceEntity}
                onSelect={handleSelect}
                onRetry={() => { void sourceQuery.refetch(); }}
              />
            </div>

            {(selectedResource || sourceState !== "ready") && (
              <ResourceCapability
                resource={selectedResource}
                catalogue={catalogue}
                state={sourceState}
              />
            )}

            {targetState === "error" ? (
              <div className="flex flex-col items-center gap-2 py-3">
                <p className="text-xs text-destructive">
                  {t("sync.mapping.catalogLoadFailed", "Could not load the local inventory catalogue.")}
                </p>
                {canReadNativeCatalogue && <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  className="h-9 gap-1.5 text-sm"
                  onClick={() => { void targetCatalogueQuery.refetch(); }}
                >
                  <RefreshCw className="h-3 w-3" />
                  {t("retry")}
                </Button>}
              </div>
            ) : (
              <>
                <FormSelect
                  id="sync-mapping-target-entity"
                  label={t("sync.mapping.targetEntityLabel", "Target entity (Piping model)")}
                  required
                  value={targetModelCurrent ? targetEntity : ""}
                  onValueChange={setTargetEntity}
                  disabled={targetModels.length === 0 || targetCatalogueQuery.isPending}
                  placeholder={t("sync.mapping.targetModelPlaceholder", "Choose a Piping model")}
                  labelClassName="text-xs font-medium text-muted-foreground"
                  triggerClassName="border-input/30"
                  options={targetModels.map((model) => ({ value: model, label: model }))}
                />
                {sourceEntity && !targetEntity && (
                  <p className="text-xs text-status-warning">
                    {t(
                      "sync.mapping.targetModelRequired",
                      "Choose the Piping model this source entity is written into.",
                    )}
                  </p>
                )}
                {targetModelMissing && (
                  <p className="text-xs text-status-warning">
                    {t(
                      "sync.mapping.targetModelUnavailable",
                      "The chosen Piping model is not in the current native catalogue. Choose it again.",
                    )}
                  </p>
                )}
              </>
            )}
          </div>
        )}

        <DialogFooter>
          <Button
            variant="outline"
            size="sm"
            className="h-9 text-sm"
            onClick={() => {
              reset();
              onOpenChange(false);
            }}
          >
            {t("cancel")}
          </Button>
          {isLocalInventory && (
            <Button
              size="sm"
              className="h-9 text-sm gap-1"
              disabled={!canAdd}
              onClick={handleAdd}
            >
              <Plus className="h-3 w-3" /> {t("add")}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
};

/**
 * The provider's declared source resources with the server-decided capability.
 * Pending, forbidden, failed, empty and filtered states are all shown as text;
 * none of them falls back to another catalogue.
 */
const SourceEntityCatalog = ({
  query,
  state,
  catalogue,
  filtered,
  selected,
  onSelect,
  onRetry,
}: {
  query: { error: unknown };
  state: "loading" | "refreshing" | "error" | "ready";
  catalogue: SourceCatalogue | null;
  filtered: SourceCatalogueResource[];
  selected: string;
  onSelect: (resource: SourceCatalogueResource) => void;
  onRetry: () => void;
}) => {
  const { t } = useTranslation();
  if (state === "loading" || state === "refreshing") {
    return (
      <p className="flex items-center justify-center gap-2 py-3 text-xs text-muted-foreground">
        <Loader2 className="h-3.5 w-3.5 animate-spin" />
        {state === "loading"
          ? t("sync.mapping.sourceCatalogueLoading", "Loading the provider's source catalogue…")
          : t(
              "sync.mapping.sourceCatalogueRefreshing",
              "Re-evaluating the provider's source catalogue…",
            )}
      </p>
    );
  }
  if (state === "error" || !catalogue) {
    const forbidden = query.error instanceof ApiError && query.error.status === 403;
    return (
      <div className="flex flex-col items-center gap-2 py-3">
        <p className="text-xs text-destructive">
          {forbidden
            ? t(
                "sync.mapping.sourceCatalogueForbidden",
                "You do not have access to this provider's source catalogue.",
              )
            : t(
                "sync.mapping.sourceCatalogueLoadFailed",
                "Could not load the provider's source catalogue.",
              )}
        </p>
        <Button
          type="button"
          size="sm"
          variant="outline"
          className="h-9 gap-1.5 text-sm"
          onClick={onRetry}
        >
          <RefreshCw className="h-3 w-3" />
          {t("retry")}
        </Button>
      </div>
    );
  }
  if (catalogue.resources.length === 0) {
    return (
      <p className="rounded-md border border-border bg-card px-3 py-3 text-xs text-muted-foreground">
        {t(
          "sync.mapping.sourceCatalogueEmpty",
          "The provider declared no source resources (coverage: {{coverage}}).",
          { coverage: catalogue.coverage },
        )}
      </p>
    );
  }
  return (
    <div className="max-h-48 overflow-y-auto rounded-md border border-border bg-card">
      {filtered.length === 0 && (
        <p className="text-xs text-muted-foreground text-center py-3">
          {t("sync.mapping.noEntityTypesFound", "No entity types found.")}
        </p>
      )}
      {filtered.map((resource) => {
        const operations = effectiveOperations(catalogue, resource.entity);
        const readable = operations.includes("read_one") || operations.includes("read_page");
        return (
          <Button variant="ghost"
            key={resource.entity}
            type="button"
            disabled={!readable}
            className={cn(
              "h-auto min-h-9 w-full flex-wrap justify-start whitespace-normal text-left px-3 py-2 text-sm hover:bg-accent transition-colors",
              selected === resource.entity && "bg-accent font-medium text-foreground",
              selected !== resource.entity && "text-muted-foreground",
            )}
            onClick={() => onSelect(resource)}
          >
            <span className="font-mono">{resource.entity}</span>
            <span className="w-full text-xs text-muted-foreground">
              {readable
                ? t("sync.mapping.sourceEntityReadAllowed", "Read permitted: {{operations}}", {
                    operations: operations.map((operation) => t(OPERATION_LABEL_KEY[operation])).join(", "),
                  })
                : t(
                    "sync.mapping.sourceEntityReadForbidden",
                    "This provider does not permit reading {{entity}}.",
                    { entity: resource.entity },
                  )}
            </span>
          </Button>
        );
      })}
    </div>
  );
};

/** Declared shape of the selected source resource, next to what the server actually granted. */
const ResourceCapability = ({
  resource,
  catalogue,
  state,
}: {
  resource: SourceCatalogueResource | null;
  catalogue: SourceCatalogue | null;
  state: "loading" | "refreshing" | "error" | "ready";
}) => {
  const { t } = useTranslation();
  if (state !== "ready" || !catalogue) {
    return (
      <div className="rounded-md border border-border bg-background px-3 py-2 text-xs text-muted-foreground">
        {state === "error"
          ? t(
              "sync.mapping.sourceCapabilityFailed",
              "The effective capability could not be refreshed, so no operation is presented as permitted.",
            )
          : t(
              "sync.mapping.sourceCapabilityPending",
              "Re-evaluating the effective capability for this provider.",
            )}
      </div>
    );
  }
  if (!resource) return null;
  const operations = effectiveOperations(catalogue, resource.entity);
  return (
    <div className="rounded-md border border-border bg-background px-3 py-2 text-xs text-muted-foreground">
      <p>
        {t("sync.mapping.sourceEffectiveOperations", "Permitted operations: {{operations}}.", {
          operations: operations.length > 0
            ? operations.map((operation) => t(OPERATION_LABEL_KEY[operation])).join(", ")
            : t("sync.mapping.sourceEffectiveOperationsNone", "none"),
        })}
      </p>
      <p>
        {t("sync.mapping.sourceCoverage", "Coverage: {{coverage}}.", {
          coverage: catalogue.coverage,
        })}{" "}
        {t("sync.mapping.fieldCount", "{{count}} fields", { count: resource.fields.length })}
      </p>
      {resource.unmappedOperations.length > 0 && (
        <p>
          {t(
            "sync.mapping.sourceUnmappedOperations",
            "Adapter-only operations, not granted: {{operations}}.",
            { operations: resource.unmappedOperations.join(", ") },
          )}
        </p>
      )}
      {catalogue.ruleApplied && (
        <p>
          {t(
            "sync.mapping.sourceRuleApplied",
            "An active field rule narrowed these operations and fields.",
          )}
        </p>
      )}
    </div>
  );
};

export default AddEntityDialog;
