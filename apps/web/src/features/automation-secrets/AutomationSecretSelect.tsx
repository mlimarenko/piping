import { useTranslation } from "react-i18next";
import FormSelect from "@/shared/ui-shared/FormSelect";
import type { AutomationSecretsState } from "./useAutomationSecrets";

const NONE = "none";

interface AutomationSecretSelectProps {
  label: string;
  value: string | null | undefined;
  onChange: (value: string | null) => void;
  secrets: AutomationSecretsState;
  disabled?: boolean;
  noneLabel?: string;
  help?: string;
}

/**
 * A failed list disables selection; it never becomes a raw credential input.
 */
export function AutomationSecretSelect({
  label,
  value,
  onChange,
  secrets,
  disabled = false,
  noneLabel,
  help,
}: AutomationSecretSelectProps) {
  const { t } = useTranslation();
  const missing = !!value && !secrets.items.some((secret) => secret.id === value);
  const options = [
    {
      value: NONE,
      label: noneLabel ?? t("automationSecrets.select.none"),
    },
    ...secrets.items.map((secret) => ({
      value: secret.id,
      label: secret.description ? `${secret.key} - ${secret.description}` : secret.key,
    })),
    ...(missing
      ? [
          {
            value,
            label: t("automationSecrets.select.unavailable"),
          },
        ]
      : []),
  ];

  return (
    <FormSelect
      label={label}
      value={value ?? NONE}
      onValueChange={(next) => onChange(next === NONE ? null : next)}
      options={options}
      disabled={disabled || secrets.isPending || secrets.isError}
      help={help}
      error={secrets.isError
        ? t("automationSecrets.select.loadFailed")
        : undefined}
    />
  );
}
