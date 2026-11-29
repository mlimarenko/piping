import { useId, useState } from "react";
import { useTranslation } from "react-i18next";
import { useDebouncedValue } from "@/shared/hooks/useDebouncedValue";
import RemovableChip from "@/shared/ui-shared/RemovableChip";
import SearchableSelect from "@/shared/ui-shared/SearchableSelect";
import {
  TARGET_RULE_FIELD_ENTITY,
  type TargetRuleUuidField,
} from "./targetRuleMatch";
import {
  useTargetRuleInventoryNames,
  useTargetRuleInventoryOptions,
} from "./useTargetRuleInventory";

const SEARCH_DEBOUNCE_MS = 250;

interface TargetRuleInventoryFieldProps {
  /** Id of the trigger, so the form label can point at it. */
  id?: string;
  field: TargetRuleUuidField;
  label: string;
  /** Selected canonical UUIDs in the order the operator chose. */
  value: string[];
  onChange: (next: string[]) => void;
  disabled?: boolean;
}

/**
 * Multi-value picker for one UUID matcher field.
 *
 * Values are bound ids: the trigger is never fed a name, and a selected value
 * that the caller may not read still stays as its id. Options come from the
 * canonical inventory list endpoint, one bounded page per search, so a large
 * catalogue is neither loaded wholesale nor presented as complete.
 */
export function TargetRuleInventoryField({
  id: controlId,
  field,
  label,
  value,
  onChange,
  disabled = false,
}: TargetRuleInventoryFieldProps) {
  const { t } = useTranslation();
  const generatedId = useId();
  const id = controlId ?? generatedId;
  const [open, setOpen] = useState(false);
  const [term, setTerm] = useState("");
  const search = useDebouncedValue(term, SEARCH_DEBOUNCE_MS);
  const options = useTargetRuleInventoryOptions(field, { search, enabled: open });
  const names = useTargetRuleInventoryNames([{ field, ids: value }]);
  const available = options.items.filter((item) => !value.includes(item.id));

  const add = (next: string) => {
    if (disabled || !next) return;
    onChange([...value, next]);
    setTerm("");
  };

  return (
    <div className="grid min-w-0 gap-2">
      {value.length > 0 && (
        <ul className="flex min-w-0 flex-wrap gap-1" aria-label={label}>
          {value.map((selected) => {
            const name = names.resolve(field, selected);
            return (
              <li key={selected} className="min-w-0">
                <RemovableChip
                  label={name ?? selected}
                  mono={!name}
                  title={selected}
                  onRemove={disabled ? undefined : () => onChange(value.filter((item) => item !== selected))}
                  removeLabel={t("observability.targetRules.removeValue", {
                    value: name ?? selected,
                  })}
                />
              </li>
            );
          })}
        </ul>
      )}
      <SearchableSelect
        id={id}
        aria-label={label}
        items={available.map((item) => ({
          id: item.id,
          label: item.label,
          searchText: item.searchText,
        }))}
        value=""
        onValueChange={add}
        disabled={disabled || !options.canRead}
        placeholder={t("observability.targetRules.addValue")}
        searchPlaceholder={t("observability.targetRules.searchValue", { field: label })}
        emptyText={
          !options.canRead
            ? t("observability.targetRules.inventoryDenied")
            : options.isError
              ? t("observability.targetRules.inventoryUnavailable")
              : t("noResults")
        }
        isLoading={open && options.canRead && options.isPending}
        shouldFilter={false}
        searchValue={term}
        onSearchValueChange={setTerm}
        onOpenChange={(next) => {
          setOpen(next);
          if (!next) setTerm("");
        }}
      />
      {!options.canRead ? (
        <p className="text-xs text-muted-foreground">
          {t("observability.targetRules.inventoryDeniedHint", {
            entity: TARGET_RULE_FIELD_ENTITY[field],
          })}
        </p>
      ) : options.isError ? (
        <p className="text-xs text-status-warning">
          {t("observability.targetRules.inventoryUnavailable")}
        </p>
      ) : open && options.total > options.items.length ? (
        <p className="text-xs text-muted-foreground">
          {t("observability.targetRules.optionLimit", {
            shown: options.items.length,
            total: options.total,
          })}
        </p>
      ) : null}
    </div>
  );
}

export default TargetRuleInventoryField;
