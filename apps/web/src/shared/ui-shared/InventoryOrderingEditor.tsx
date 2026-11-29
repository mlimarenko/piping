import { useTranslation } from "react-i18next";
import type { InventoryOrdering } from "@/shared/settings/inventoryOrdering";
import { MoreHorizontal } from "lucide-react";
import SearchableSelect from "@/shared/ui-shared/SearchableSelect";
import { DropdownMenu, DropdownMenuTrigger, DropdownMenuContent, DropdownMenuItem } from "@/shared/ui-primitives/dropdown-menu";
import { Button } from "@/shared/ui-primitives/button";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/shared/ui-primitives/tooltip";

export interface InventoryOrderingField {
  key: string;
  label: string;
  kind: "scalar" | "category";
  categoryOptions?: readonly { id: string; label: string }[];
}

function move<T>(items: readonly T[], from: number, to: number): T[] {
  const next = [...items]; const item = next[from];
  if (item === undefined || to < 0 || to >= next.length) return next;
  next.splice(from, 1); next.splice(to, 0, item); return next;
}

export function InventoryOrderingEditor({ value, availableFields, onChange, disabled = false }: {
  value: readonly InventoryOrdering[]; availableFields: readonly InventoryOrderingField[];
  onChange: (value: InventoryOrdering[]) => void; disabled?: boolean;
}) {
  const { t } = useTranslation();
  const label = (key: string, fallback: string) => t(`inventoryOrdering.${key}`, { defaultValue: fallback });
  const emit = (next: readonly InventoryOrdering[]) => onChange(next.filter((entry) => availableFields.some((field) => field.key === entry.field)).slice(0, 8));
  const update = (index: number, item: InventoryOrdering) => emit(value.map((entry, i) => i === index ? item : entry));
  const unused = availableFields.filter((field) => !value.some((entry) => entry.field === field.key));
  const actions = (name: string, index: number, length: number, onMove: (to: number) => void, onRemove: () => void) => <DropdownMenu>
    <Tooltip><TooltipTrigger asChild><DropdownMenuTrigger asChild><Button type="button" variant="ghost" size="icon" disabled={disabled} aria-label={`${label("actions", "Actions")} ${name}`}><MoreHorizontal className="size-4" /></Button></DropdownMenuTrigger></TooltipTrigger><TooltipContent>{label("actions", "Actions")}</TooltipContent></Tooltip>
    <DropdownMenuContent align="end"><DropdownMenuItem disabled={index === 0} onSelect={() => onMove(index - 1)}>{label("moveUp", "Move up")}</DropdownMenuItem><DropdownMenuItem disabled={index === length - 1} onSelect={() => onMove(index + 1)}>{label("moveDown", "Move down")}</DropdownMenuItem><DropdownMenuItem onSelect={onRemove}>{label("remove", "Remove")}</DropdownMenuItem></DropdownMenuContent>
  </DropdownMenu>;
  return <div className="flex flex-col gap-3">
    {value.map((entry, index) => {
      const field = availableFields.find((item) => item.key === entry.field);
      const ids = entry.category_value_ids ?? []; const choices = field?.categoryOptions ?? [];
      return <div key={entry.field} className="flex flex-col gap-1 border-b border-border pb-2">
        <div className="flex min-w-0 flex-wrap items-center gap-2"><div className="min-w-32 flex-1">
          <SearchableSelect
            value={entry.field}
            selectedLabel={field?.label ?? label("unavailable", "Unavailable field")}
            disabled={disabled}
            aria-label={`${label("field", "Field")} ${index + 1}`}
            searchPlaceholder={t("search")}
            items={availableFields.filter((item) => item.key === entry.field || unused.some((unusedField) => unusedField.key === item.key)).map((item) => ({ id: item.key, label: item.label }))}
            onValueChange={(key) => {
              if (key !== entry.field && unused.some((item) => item.key === key)) {
                update(index, { field: key, direction: entry.direction });
              }
            }}
          />
        </div>
          <Button type="button" variant="outline" size="sm" disabled={disabled} aria-label={`${label("direction", "Direction")} ${index + 1}`} onClick={() => update(index, { ...entry, direction: entry.direction === "asc" ? "desc" : "asc" })}>{entry.direction === "asc" ? label("ascending", "Ascending") : label("descending", "Descending")}</Button>
          {actions(field?.label ?? label("unavailable", "Unavailable field"), index, value.length, (to) => emit(move(value, index, to)), () => emit(value.filter((_, i) => i !== index)))}
        </div>
        {field?.kind === "category" && <div className="flex min-w-0 flex-col gap-1 pl-3">
          {ids.length > 0 && <>
            <span className="text-xs text-muted-foreground">{label("categoryOrder", "Category order")} · {ids.length}</span>
            <div role="region" aria-label={`${label("categoryOrder", "Category order")} ${field.label}`} tabIndex={0} className="max-h-64 min-w-0 overflow-y-auto rounded-md border border-border p-1 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2">
              {ids.map((id, i) => { const name = choices.find((option) => option.id === id)?.label ?? label("unavailableCategory", "Unavailable category"); return <div key={id} className="flex min-w-0 items-center gap-2 text-sm"><span className="min-w-0 flex-1 truncate">{name}</span>{actions(name, i, ids.length, (to) => update(index, { ...entry, category_value_ids: move(ids, i, to) }), () => update(index, { ...entry, category_value_ids: ids.filter((item) => item !== id) }))}</div>; })}
            </div>
          </>}
          {choices.some((option) => !ids.includes(option.id)) && <SearchableSelect value="" disabled={disabled || ids.length >= 100} aria-label={`${label("addCategory", "Add category")} ${field.label}`} placeholder={label("addCategory", "Add category")} searchPlaceholder={t("search")} items={choices.filter((option) => !ids.includes(option.id)).map((option) => ({ id: option.id, label: option.label }))} onValueChange={(id) => update(index, { ...entry, category_value_ids: [...ids, id] })} />}
        </div>}
      </div>;
    })}
    <SearchableSelect value="" disabled={disabled || value.length >= 8 || unused.length === 0} aria-label={label("add", "Add ordering key")} placeholder={label("add", "Add ordering key")} searchPlaceholder={t("search")} items={unused.map((field) => ({ id: field.key, label: field.label }))} onValueChange={(field) => emit([...value, { field, direction: "asc" }])} />
  </div>;
}
