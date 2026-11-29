import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import type { CustomFieldDefinition } from "@/features/inventory/custom-fields-api";
import { inventoryResourceOptionsQuery } from "@/features/inventory/resourceOptions";
import type { InventoryEntityKey } from "@/shared/api/types";
import FormField from "@/shared/ui-shared/FormField";
import MultiSelect from "@/shared/ui-shared/MultiSelect";

export type CustomFieldApplicability = NonNullable<CustomFieldDefinition["applicability"]>;

const selectors = [
  { key: "site_type_ids", entity: "Site Types", label: "siteTypes" },
  { key: "device_role_ids", entity: "Device Roles", label: "deviceRoles" },
  { key: "device_type_ids", entity: "Device Types", label: "deviceTypes" },
] as const;

function SelectorField({ entity, label, value, onChange, disabled }: {
  entity: InventoryEntityKey;
  label: string;
  value: string[];
  onChange: (ids: string[]) => void;
  disabled: boolean;
}) {
  const { t } = useTranslation();
  const query = useQuery(inventoryResourceOptionsQuery(entity));
  const items = (query.data?.items ?? []).map(item => ({ id: item.id, label: item.name }));
  const known = new Set(items.map(item => item.id));
  for (const id of value) {
    if (!known.has(id)) items.push({ id, label: t("customFields.def.applicabilityUnavailable", { id: id.slice(0, 8) }) });
  }
  return <FormField label={label} help={query.isError ? t("customFields.def.applicabilityLoadError") : undefined}>
    <MultiSelect
      items={items}
      value={value}
      onValueChange={onChange}
      aria-label={label}
      placeholder={t("customFields.def.applicabilityAny")}
      disabled={disabled || query.isPending || query.isError}
    />
  </FormField>;
}

export function CustomFieldApplicabilityEditor({ value, onChange, disabled = false }: {
  value: CustomFieldApplicability;
  onChange: (value: CustomFieldApplicability) => void;
  disabled?: boolean;
}) {
  const { t } = useTranslation();
  return <div className="flex min-w-0 flex-col gap-4">
    <p className="text-xs text-muted-foreground">{t("customFields.def.applicabilityHint")}</p>
    {selectors.map(selector => <SelectorField
      key={selector.key}
      entity={selector.entity}
      label={t(`customFields.def.${selector.label}`)}
      value={value[selector.key] ?? []}
      onChange={ids => onChange({ ...value, [selector.key]: ids })}
      disabled={disabled}
    />)}
  </div>;
}
