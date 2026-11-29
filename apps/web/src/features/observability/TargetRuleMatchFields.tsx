import { useTranslation } from "react-i18next";
import { statusOptions } from "@/features/inventory/components/inventory/inventoryTypes";
import FormField from "@/shared/ui-shared/FormField";
import FormGrid from "@/shared/ui-shared/FormGrid";
import FormSection from "@/shared/ui-shared/FormSection";
import MultiSelect from "@/shared/ui-shared/MultiSelect";
import TargetRuleInventoryField from "./TargetRuleInventoryField";
import {
  TARGET_RULE_FIELD_LABEL_KEY,
  TARGET_RULE_KINDS,
  TARGET_RULE_UUID_FIELDS,
  type TargetRuleMatchDraft,
  type TargetRuleMatchField,
} from "./targetRuleMatch";

interface TargetRuleMatchFieldsProps {
  match: TargetRuleMatchDraft;
  onChange: (next: TargetRuleMatchDraft) => void;
  disabled?: boolean;
}

/**
 * The canonical rule predicate editor: exactly the seven contract fields, each
 * one a multi-value chip field. Fields combine with AND, values inside a field
 * with OR — the section copy states that instead of leaving it to a tooltip.
 */
export function TargetRuleMatchFields({
  match,
  onChange,
  disabled = false,
}: TargetRuleMatchFieldsProps) {
  const { t } = useTranslation();
  const label = (field: TargetRuleMatchField) => t(TARGET_RULE_FIELD_LABEL_KEY[field]);

  const setField = (field: TargetRuleMatchField, values: string[]) => {
    onChange({ ...match, [field]: values });
  };

  return (
    <FormSection
      title={t("observability.targetRules.matchTitle")}
      description={t("observability.targetRules.matchHint")}
    >
      <FormGrid className="min-w-0 gap-4 md:grid-cols-2">
        <FormField label={label("kind")}>
          <MultiSelect
            items={TARGET_RULE_KINDS.map((kind) => ({
              id: kind,
              label:
                kind === "device"
                  ? t("observability.coverage.kind.device")
                  : t("observability.coverage.kind.virtual_machine"),
            }))}
            value={match.kind}
            onValueChange={(values) => setField("kind", values)}
            placeholder={t("observability.targetRules.anyValue")}
            searchPlaceholder={t("search")}
            emptyText={t("noResults")}
            disabled={disabled}
            aria-label={label("kind")}
          />
        </FormField>

        <FormField label={label("status")}>
          <MultiSelect
            items={statusOptions.map((option) => ({ id: option.value, label: t(option.label) }))}
            value={match.status}
            onValueChange={(values) => setField("status", values)}
            placeholder={t("observability.targetRules.anyValue")}
            searchPlaceholder={t("search")}
            emptyText={t("noResults")}
            disabled={disabled}
            aria-label={label("status")}
          />
        </FormField>

        {TARGET_RULE_UUID_FIELDS.map((field) => (
          <FormField
            key={field}
            htmlFor={`target-rule-${field}`}
            label={label(field)}
          >
            <TargetRuleInventoryField
              id={`target-rule-${field}`}
              field={field}
              label={label(field)}
              value={match[field]}
              onChange={(values) => setField(field, values)}
              disabled={disabled}
            />
          </FormField>
        ))}
      </FormGrid>
    </FormSection>
  );
}

export default TargetRuleMatchFields;
