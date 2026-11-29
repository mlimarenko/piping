import SearchableSelect from "@/shared/ui-shared/SearchableSelect";
import { useState } from "react";
import { useQueries, useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { listAllResources } from "@/features/inventory/api";
import { listInventoryFields } from "@/features/inventory/list-fields-api";
import { tabConfig } from "@/features/inventory/components/inventory/inventoryTypes";
import { inventoryResourceDisplayName } from "@/features/inventory/resourceOptions";
import { InventoryOrderingEditor, type InventoryOrderingField } from "@/shared/ui-shared/InventoryOrderingEditor";
import { normalizeInventoryOrdering } from "@/shared/settings/inventoryOrdering";
import type { InventoryEntityKey } from "@/shared/api/types";

const contexts = [
  { key: "connections", label: "inventoryOrdering.connectionsContext", fallback: "Connections" },
  { key: "dcim.site", entity: "Sites" },
  { key: "dcim.sitetype", entity: "Site Types" },
  { key: "dcim.devicerole", entity: "Device Roles" },
  { key: "dcim.devicetype", entity: "Device Types" },
  { key: "dcim.device", entity: "Devices" },
  { key: "virtualization.virtualmachine", entity: "Virtual Machines" },
] as const;

function categoryEntity(value: string | null | undefined): InventoryEntityKey | undefined {
  return tabConfig.find((item) => item.key === value)?.key;
}

export function InventoryOrderingSetting({ value, onChange, disabled }: { value: unknown; onChange: (value: unknown) => void; disabled?: boolean }) {
  const { t } = useTranslation();
  const [context, setContext] = useState<string>("connections");
  const preference = normalizeInventoryOrdering(value);
  const query = useQuery({
    queryKey: ["inventory", "list-fields", context],
    queryFn: () => listInventoryFields(context),
  });
  // Do not use placeholder or mismatched metadata when the context changes.
  const metadata = query.isSuccess && !query.isError && query.data.context === context ? query.data : undefined;
  const ordering = preference.contexts[context] ?? normalizeInventoryOrdering({ contexts: { [context]: metadata?.ordering } }).contexts[context] ?? [];
  const sortable = metadata?.fields.filter((field) => field.sortable && (!field.category_entity || categoryEntity(field.category_entity))) ?? [];
  const entities = [...new Set(sortable
    .filter((field) => ordering.some((entry) => entry.field === field.field))
    .map((field) => categoryEntity(field.category_entity))
    .filter((entity): entity is InventoryEntityKey => entity !== undefined))];
  const categoryQueries = useQueries({ queries: entities.map((entity) => ({
    queryKey: ["inventory", "resources", entity, "ordering-options"],
    queryFn: () => listAllResources(entity),
    staleTime: 60_000,
  })) });
  const availableFields: InventoryOrderingField[] = sortable.map((field) => {
    const entity = categoryEntity(field.category_entity);
    const categoryIndex = entity ? entities.indexOf(entity) : -1;
    return {
      key: field.field,
      label: t(field.label_key, { defaultValue: field.label || field.field }),
      kind: entity ? "category" : "scalar",
      categoryOptions: categoryIndex < 0 ? [] : (categoryQueries[categoryIndex]?.data ?? []).map((resource) => ({ id: resource.id, label: inventoryResourceDisplayName(resource) })),
    };
  });
  const ready = Boolean(metadata) && !query.isFetching && categoryQueries.every((item) => item.isSuccess && !item.isFetching);
  return <div className="flex flex-col gap-3">
    <label className="flex flex-col gap-1">
      {t("inventoryOrdering.context", { defaultValue: "Context" })}
      <SearchableSelect aria-label={t("inventoryOrdering.context", { defaultValue: "Context" })} value={context} onValueChange={setContext} disabled={disabled} searchPlaceholder={t("search")} items={contexts.map((item) => ({ id: item.key, label: "entity" in item ? t(`inventory.resources.entities.${item.entity}.other`, { defaultValue: item.entity }) : t(item.label, { defaultValue: item.fallback }) }))} />
    </label>
    {!metadata && <p role="status">{query.isError ? t("unknownError") : t("loading", { defaultValue: "Loading…" })}</p>}
    {metadata && categoryQueries.some((item) => item.isError) && <p role="status">{t("unknownError")}</p>}
    <InventoryOrderingEditor value={metadata ? ordering : []} availableFields={availableFields} disabled={disabled || !ready} onChange={(next) => onChange({ contexts: { ...preference.contexts, [context]: next } })} />
  </div>;
}
