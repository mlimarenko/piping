import { useTranslation } from "react-i18next";
import { cn } from "@/shared/lib/utils";
import RemovableChip from "@/shared/ui-shared/RemovableChip";
import { statusOptions } from "@/features/inventory/components/inventory/inventoryTypes";
import {
  TARGET_RULE_FIELD_LABEL_KEY,
  targetRuleKindKey,
  targetRuleMatchChips,
  type TargetRuleMatchDraft,
  type TargetRuleMatchField,
} from "./targetRuleMatch";

export interface TargetRuleMatchSummaryProps {
  match: TargetRuleMatchDraft;
  /**
   * Real inventory name of a chosen identity. Returning undefined keeps the
   * stored UUID visible; the submitted value is never a name.
   */
  resolveValue?: (field: TargetRuleMatchField, value: string) => string | undefined;
  /** Shown when the predicate constrains nothing. */
  emptyLabel: string;
  /** `compact` prints one chip per field instead of one per value. */
  variant?: "full" | "compact";
  className?: string;
}

/** Canonical read-only chip summary of a rule predicate. */
export function TargetRuleMatchSummary({
  match,
  resolveValue,
  emptyLabel,
  variant = "full",
  className,
}: TargetRuleMatchSummaryProps) {
  const { t } = useTranslation();
  const chips = targetRuleMatchChips(match);
  if (chips.length === 0) {
    return <span className={cn("text-xs text-muted-foreground", className)}>{emptyLabel}</span>;
  }

  const valueLabel = (field: TargetRuleMatchField, value: string): string => {
    if (field === "kind") {
      const key = targetRuleKindKey(value);
      return key ? t(key) : value;
    }
    if (field === "status") {
      const option = statusOptions.find((candidate) => candidate.value === value);
      return option ? t(option.label) : value;
    }
    return resolveValue?.(field, value) ?? value;
  };

  return (
    <ul className={cn("flex min-w-0 flex-wrap items-center gap-1", className)}>
      {chips.map(({ field, values }) =>
        variant === "compact" ? (
          <li key={field} className="min-w-0">
            <RemovableChip
              sublabel={t(TARGET_RULE_FIELD_LABEL_KEY[field])}
              label={
                values.length === 1
                  ? valueLabel(field, values[0] ?? "")
                  : t("observability.targetRules.selectedValues", { count: values.length })
              }
              title={values.join(", ")}
            />
          </li>
        ) : (
          values.map((value) => {
            const name = field === "kind" || field === "status" ? undefined : resolveValue?.(field, value);
            return (
              <li key={`${field}:${value}`} className="min-w-0">
                <RemovableChip
                  sublabel={t(TARGET_RULE_FIELD_LABEL_KEY[field])}
                  label={valueLabel(field, value)}
                  mono={field !== "kind" && field !== "status" && !name}
                  title={name ? `${value}` : undefined}
                />
              </li>
            );
          })
        ),
      )}
    </ul>
  );
}

export default TargetRuleMatchSummary;
