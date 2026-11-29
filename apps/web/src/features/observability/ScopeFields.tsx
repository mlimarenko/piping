import { useId, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQuery } from "@tanstack/react-query";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { searchConnectionTargets } from "@/features/connections/api";
import { listResourcesForTable } from "@/features/inventory/api";
import { inventoryRelationKey, useInventoryRelations } from "@/features/inventory/relationLabels";
import { inventoryResourceOption } from "@/features/inventory/resourceOptions";
import { Input } from "@/shared/ui-primitives/input";
import EntitySelect from "@/shared/ui-shared/EntitySelect";
import FormField from "@/shared/ui-shared/FormField";
import FormGrid from "@/shared/ui-shared/FormGrid";
import FormSelect from "@/shared/ui-shared/FormSelect";
import SearchableSelect from "@/shared/ui-shared/SearchableSelect";
import {
  MONITORING_SCOPE_I18N_KEY,
  MONITORING_SCOPE_LABEL,
  MONITORING_SCOPE_TYPES,
  scopeTargetLabel,
  type MonitoringScopeType,
} from "./scope";
import type { ScopeEntities } from "./useScopeEntities";

const REFERENCE_SEARCH_LIMIT = 50;
const REFERENCE_SEARCH_DEBOUNCE_MS = 250;

export interface ScopeTargetOption {
  id: string;
  name: string;
  /** Secondary label that distinguishes equal names, e.g. a VRF or site. */
  subtitle?: string;
  searchText?: string;
}

interface ScopeFieldsProps<TScope extends string = MonitoringScopeType> {
  scopeType: TScope;
  scopeId: string;
  onScopeTypeChange: (next: TScope) => void;
  onScopeIdChange: (next: string) => void;
  entities: ScopeEntities;
  disabled?: boolean;
  /** Restrict the picker to a subset (defaults to every monitoring scope). */
  scopeTypes?: readonly TScope[];
  /** Target options for scope types `entities.optionsByScope` does not carry. */
  targetOptions?: Partial<Record<TScope, ScopeTargetOption[]>>;
  /** Labels for scope types outside the shared `observability.scope.*` keys. */
  scopeLabels?: Partial<Record<TScope, string>>;
}

const isMonitoringScope = (scope: string): scope is MonitoringScopeType =>
  (MONITORING_SCOPE_TYPES as readonly string[]).includes(scope);

interface ReferenceScopePickerProps {
  id: string;
  value: string;
  onChange: (next: string) => void;
  disabled?: boolean;
  selectedLabel: string;
  canSearch: boolean;
  provider: "connection_target" | "ip_address";
  search: (term: string) => Promise<ScopeTargetOption[]>;
  searchPlaceholder: string;
}

/**
 * Server-side scope target picker shared by the large catalogues.
 *
 * The option query runs only while the picker is open and the operator may read
 * the catalogue; it asks for one bounded page as the term changes, so no scope
 * downloads its whole catalogue. The selected id is preserved even when it is
 * not on the current page: its label comes from the caller's canonical
 * selected-reference owner, and a chosen option is cached for immediate display.
 */
function ReferenceScopePicker({
  id,
  value,
  onChange,
  disabled = false,
  selectedLabel,
  canSearch,
  provider,
  search,
  searchPlaceholder,
}: ReferenceScopePickerProps) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [term, setTerm] = useState("");
  const [debounced, setDebounced] = useState("");
  const debounceTimer = useRef<number | undefined>(undefined);
  const [nameCache, setNameCache] = useState<Map<string, string>>(new Map());

  const optionsQuery = useQuery({
    queryKey: ["observability", "scope-reference-search", provider, debounced],
    queryFn: () => search(debounced),
    enabled: open && canSearch,
    staleTime: 30_000,
  });

  const options = canSearch && !optionsQuery.isError ? optionsQuery.data ?? [] : [];
  const selectedName = value ? (canSearch ? nameCache.get(value) : undefined) ?? selectedLabel : null;

  const handleTermChange = (next: string) => {
    setTerm(next);
    if (debounceTimer.current) window.clearTimeout(debounceTimer.current);
    debounceTimer.current = window.setTimeout(
      () => setDebounced(next),
      REFERENCE_SEARCH_DEBOUNCE_MS,
    );
  };

  return (
    <SearchableSelect
      id={id}
      disabled={disabled}
      value={value}
      selectedLabel={selectedName}
      onValueChange={(next) => {
        if (disabled) return;
        const selected = options.find((option) => option.id === next);
        if (selected) {
          setNameCache((current) => new Map(current).set(selected.id, scopeTargetLabel(selected)));
        }
        onChange(next);
        setTerm("");
        setDebounced("");
      }}
      onOpenChange={(next) => {
        setOpen(next);
        if (!next) {
          setTerm("");
          setDebounced("");
        }
      }}
      items={options.map((option) => ({
        id: option.id,
        label: option.name,
        subtitle: option.subtitle,
        searchText: option.searchText,
      }))}
      shouldFilter={false}
      searchValue={term}
      onSearchValueChange={handleTermChange}
      isLoading={open && canSearch && optionsQuery.isPending}
      placeholder={t("observability.scope.pickTarget", {
        defaultValue: "Pick a target...",
      })}
      searchPlaceholder={searchPlaceholder}
      emptyText={t(!canSearch ? "observability.workflow.nameUnavailable" : optionsQuery.isError ? "observability.entityLoadFailed" : "noResults")}
    />
  );
}

function ConnectionTargetScopePicker({
  value,
  onChange,
  disabled = false,
  id,
  selectedLabel,
}: {
  value: string;
  onChange: (next: string) => void;
  disabled?: boolean;
  id: string;
  selectedLabel: string;
}) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  return (
    <ReferenceScopePicker
      id={id}
      value={value}
      onChange={onChange}
      disabled={disabled}
      selectedLabel={selectedLabel}
      canSearch={can("READ", "CONNECTION_TARGET")}
      provider="connection_target"
      search={(term) => searchConnectionTargets(term, REFERENCE_SEARCH_LIMIT)}
      searchPlaceholder={t("observability.scope.searchConnectionTarget", {
        defaultValue: "Search connection targets…",
      })}
    />
  );
}

function IpAddressScopePicker({
  value,
  onChange,
  disabled = false,
  id,
  fallbackLabel,
}: {
  value: string;
  onChange: (next: string) => void;
  disabled?: boolean;
  id: string;
  fallbackLabel: string;
}) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const canRead = can("READ", "INVENTORY");
  const refs = useMemo(
    () => (value ? [{ entity: "IP Addresses" as const, id: value }] : []),
    [value],
  );
  const related = useInventoryRelations(refs, canRead && Boolean(value));
  const selected = value ? related.get(inventoryRelationKey("IP Addresses", value)) : undefined;
  const selectedOption = selected
    ? inventoryResourceOption("IP Addresses", selected)
    : null;
  return (
    <ReferenceScopePicker
      id={id}
      value={value}
      onChange={onChange}
      disabled={disabled}
      selectedLabel={selectedOption ? scopeTargetLabel(selectedOption) : fallbackLabel}
      canSearch={canRead}
      provider="ip_address"
      search={async (term) => {
        const page = await listResourcesForTable("IP Addresses", {
          limit: REFERENCE_SEARCH_LIMIT,
          offset: 0,
          search: term || undefined,
        });
        return page.items.map((resource) => {
          const option = inventoryResourceOption("IP Addresses", resource);
          return {
            id: option.id,
            name: option.name,
            subtitle: option.subtitle,
            searchText: option.searchText,
          };
        });
      }}
      searchPlaceholder={t("observability.scope.searchIpAddress", {
        defaultValue: "Search IP addresses…",
      })}
    />
  );
}

/**
 * Scope-type select + dependent target picker. `global` carries no target;
 * every other layer requires a concrete entity id.
 */
const ScopeFields = <TScope extends string = MonitoringScopeType>({
  scopeType,
  scopeId,
  onScopeTypeChange,
  onScopeIdChange,
  entities,
  disabled = false,
  scopeTypes,
  targetOptions: extraTargetOptions,
  scopeLabels,
}: ScopeFieldsProps<TScope>) => {
  const { t } = useTranslation();
  const targetId = useId();
  const currentScope: string = scopeType;
  const options: ScopeTargetOption[] = scopeType === "global"
    ? []
    : extraTargetOptions?.[scopeType]
      ?? (isMonitoringScope(currentScope) && currentScope !== "global" ? entities.optionsByScope[currentScope] ?? [] : []);
  const labelFor = (scope: string): string => {
    const override = Object.entries(scopeLabels ?? {}).find(([key]) => key === scope)?.[1];
    if (typeof override === "string") return override;
    if (!isMonitoringScope(scope)) return scope;
    return t(`observability.scope.${MONITORING_SCOPE_I18N_KEY[scope]}`, {
      defaultValue: MONITORING_SCOPE_LABEL[scope],
    });
  };

  return (
    <FormGrid className="gap-4 sm:grid-cols-2">
      <FormSelect
        disabled={disabled}
        value={scopeType}
        onValueChange={(value) => {
          if (disabled) return;
          onScopeTypeChange(value as TScope);
          onScopeIdChange("");
        }}
        label={t("observability.scope.typeLabel", { defaultValue: "Scope" })}
        options={(scopeTypes ?? MONITORING_SCOPE_TYPES).map((scope) => ({
          value: scope,
          label: labelFor(scope),
        }))}
      />
      <FormField
        htmlFor={targetId}
        label={t("observability.scope.targetLabel", { defaultValue: "Target" })}
        required={scopeType !== "global"}
      >
        {scopeType === "global" ? (
          <Input
            id={targetId}
            value={t("observability.scope.appliesAll", { defaultValue: "Applies everywhere" })}
            disabled
          />
        ) : scopeType === "connection_target" ? (
          <ConnectionTargetScopePicker id={targetId} value={scopeId} selectedLabel={entities.resolveName("connection_target", scopeId)} onChange={onScopeIdChange} disabled={disabled} />
        ) : scopeType === "ip_address" ? (
          <IpAddressScopePicker id={targetId} value={scopeId} fallbackLabel={entities.resolveName("ip_address", scopeId)} onChange={onScopeIdChange} disabled={disabled} />
        ) : (
          <EntitySelect
            id={targetId}
            disabled={disabled}
            value={scopeId}
            selectedLabel={scopeId ? entities.resolveName(scopeType, scopeId) : null}
            onValueChange={(value) => { if (!disabled) onScopeIdChange(value); }}
            placeholder={t("observability.scope.pickTarget", {
              defaultValue: "Pick a target…",
            })}
            searchPlaceholder={t("search")}
            items={options.map((option) => ({ id: option.id, label: option.name }))}
          />
        )}
      </FormField>
    </FormGrid>
  );
};

export default ScopeFields;
