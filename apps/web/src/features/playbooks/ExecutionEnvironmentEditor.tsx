import { useId } from "react";
import { useTranslation } from "react-i18next";

import EntityEditorPage from "@/shared/ui-shared/EntityEditorPage";
import { Input } from "@/shared/ui-primitives/input";
import { Textarea } from "@/shared/ui-primitives/textarea";
import FormSelect from "@/shared/ui-shared/FormSelect";

import FormField from "@/shared/ui-shared/FormField";
import FormGrid from "@/shared/ui-shared/FormGrid";
import { FieldHelp } from "./FieldHelp";
import { ToggleField } from "./PlaybookFormFields";
import type { ExecutionEnvironmentForm } from "./playbookFormModels";

export function ExecutionEnvironmentEditor({
  form,
  onFormChange: changeDraft,
  onBack,
  onSubmit,
  submitting,
  dirty = false,
}: Readonly<{
  form: ExecutionEnvironmentForm;
  onFormChange: React.Dispatch<React.SetStateAction<ExecutionEnvironmentForm>>;
  onBack: () => void;
  onSubmit: () => void;
  submitting: boolean;
  dirty?: boolean;
}>) {
  const { t } = useTranslation();
  const fieldId = useId();
  const onFormChange: typeof changeDraft = (next) => { if (!submitting) changeDraft(next); };
  return (
    <EntityEditorPage scope="routed"
      title={t("playbooks.page.dialogs.executionEnvironment.title")}
      description={t("playbooks.page.dialogs.executionEnvironment.description")}
      onBack={() => { if (!submitting) onBack(); }}
      backLabel={t("back")}
      onSave={onSubmit}
      saveLabel={t("create")}
      saving={submitting}
      saveDisabled={!form.name.trim() || !form.image.trim()}
      onCancel={onBack}
      cancelLabel={t("cancel")}
      dirty={dirty}
      dirtyMessage={t("editor.unsavedChanges", { defaultValue: "You have unsaved changes" })}
    >
      <fieldset disabled={submitting} inert={submitting} className="min-w-0">
        <FormGrid className="min-w-0 gap-4 md:grid-cols-2">
        <FormField label={t("name")} htmlFor={`${fieldId}-name`}>
          <Input
            id={`${fieldId}-name`}
            className="h-9 text-sm"
            value={form.name}
            onChange={(event) => onFormChange((prev) => ({ ...prev, name: event.target.value }))}
          />
        </FormField>
        <FormField label={t("playbooks.page.fields.image")} className="md:col-span-2" required htmlFor={`${fieldId}-image`} labelAccessory={<FieldHelp text={t("playbooks.page.executionEnvironments.imageHelp")} />}>
          <Textarea
            id={`${fieldId}-image`}
            className="min-h-20 min-w-0 resize-y break-all font-mono text-sm"
            rows={4}
            required
            placeholder="registry.example.com/runner:1.0"
            value={form.image}
            onChange={(event) => onFormChange((prev) => ({ ...prev, image: event.target.value }))}
          />
        </FormField>
        <FormField label={t("playbooks.page.fields.description")} className="md:col-span-2" htmlFor={`${fieldId}-description`}>
          <Input
            id={`${fieldId}-description`}
            className="h-9 text-sm"
            value={form.description}
            onChange={(event) =>
              onFormChange((prev) => ({ ...prev, description: event.target.value }))
            }
          />
        </FormField>
        <FormSelect
          value={form.pullPolicy}
          onValueChange={(pullPolicy) => onFormChange((prev) => ({ ...prev, pullPolicy }))}
          label={t("playbooks.page.executionEnvironments.pullPolicy")}
          options={["if_not_present", "always", "never"].map((policy) => ({
            value: policy,
            label: t(`playbooks.page.executionEnvironments.pullPolicies.${policy}`),
          }))}
        />
        <FormField label={t("playbooks.page.fields.runnerGroup")} htmlFor={`${fieldId}-runner-group`}>
          <Input
            id={`${fieldId}-runner-group`}
            className="h-9 text-sm"
            value={form.runnerGroup}
            onChange={(event) =>
              onFormChange((prev) => ({ ...prev, runnerGroup: event.target.value }))
            }
          />
        </FormField>
        <ToggleField
          label={t("enabled")}
          checked={form.enabled}
          disabled={submitting}
          onCheckedChange={(enabled) => onFormChange((prev) => ({ ...prev, enabled }))}
        />
        </FormGrid>
      </fieldset>
    </EntityEditorPage>
  );
}
