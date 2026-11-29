import { useTranslation } from "react-i18next";
import FormSelect from "@/shared/ui-shared/FormSelect";
import { MONITORING_ALERT_SOURCE_TYPES, MONITORING_SOURCE_TYPES } from "./monitoringTaxonomy";

interface MonitoringSourceFamilyFieldProps {
  kind?: "metrics" | "alerts";
  value: string;
  onValueChange: (value: string) => void;
  disabled?: boolean;
  /** Family choices the backend cannot accept for the record being edited. */
  isValueDisabled?: (value: string) => boolean;
}

export default function MonitoringSourceFamilyField({
  kind = "metrics", value, onValueChange, disabled, isValueDisabled,
}: MonitoringSourceFamilyFieldProps) {
  const { t } = useTranslation();
  const source = kind === "metrics" ? "source" : "alertSource";
  const types = kind === "metrics" ? MONITORING_SOURCE_TYPES : MONITORING_ALERT_SOURCE_TYPES;
  return (
    <FormSelect
      label={t(`observability.${source}.family`)}
      value={value}
      onValueChange={onValueChange}
      disabled={disabled}
      help={t(`observability.${source}.families.${value}.description`, { defaultValue: "" })}
      options={types.map((type) => ({
        value: type,
        label: t(`observability.${source}.families.${type}.label`),
        disabled: isValueDisabled?.(type),
      }))}
    />
  );
}
