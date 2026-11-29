import { useMemo, useState, type ReactNode } from "react";
import { useNavigate, useParams } from "react-router";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useApiMutation } from "@/shared/api/hooks";
import { ApiError } from "@/shared/api/client";
import { RequireCapability } from "@/shared/auth/permissions";
import { usePermissions } from "@/shared/auth/permissionsContext";
import EntityEditorPage from "@/shared/ui-shared/EntityEditorPage";
import FormField from "@/shared/ui-shared/FormField";
import FormSection from "@/shared/ui-shared/FormSection";
import MultiSelect from "@/shared/ui-shared/MultiSelect";
import PageState from "@/shared/ui-shared/PageState";
import { Switch } from "@/shared/ui-primitives/switch";
import { Button } from "@/shared/ui-primitives/button";
import {
  createTargetRule,
  getTargetRule,
  updateTargetRule,
  type TargetRule,
  type TargetRuleWriteRequest,
} from "./api";
import { invalidateMonitoringTargetRuleCaches } from "./keys";
import {
  targetRuleDetailHref,
  targetRulesHref,
} from "./observabilityRoutes";
import { targetRuleDetailKey } from "./targetRuleQueries";
import {
  invalidTargetRuleUuidValues,
  parseTargetRuleMatch,
  targetRuleDraftBody,
  targetRuleDraftKey,
  type TargetRuleDraftValues,
} from "./targetRuleMatch";
import TargetRuleMatchFields from "./TargetRuleMatchFields";
import TargetRulePreviewPanel from "./TargetRulePreviewPanel";
import { useTargetRuleDraftPreview } from "./useTargetRuleDraftPreview";
import {
  targetRuleInventoryNameRequests,
  useTargetRuleInventoryNames,
} from "./useTargetRuleInventory";
import { useMonitoringProfileOptions } from "./useMonitoringProfileOptions";

const NEW_RULE_TITLE_KEY = "observability.targetRules.new";
const EDIT_RULE_TITLE_KEY = "observability.targetRules.edit";

function saveFailureKey(error: ApiError): string {
  if (error.status === 403) return "observability.targetRules.errors.permission";
  if (error.status === 400) return "observability.targetRules.errors.validation";
  return "observability.targetRules.errors.network";
}

function RuleForm({ editing }: { editing: TargetRule | null }) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const qc = useQueryClient();
  const navigate = useNavigate();
  const allowed = can(editing ? "UPDATE" : "CREATE", "MONITORING", "entry");
  const canPreview = can("READ", "MONITORING", "entry");

  const [baseline] = useState<TargetRuleDraftValues>(() => ({
    match: parseTargetRuleMatch(editing?.canonical_match),
    enabled: editing?.enabled ?? true,
    profile_ids: editing?.profile_ids ?? [],
  }));
  const [draft, setDraft] = useState<TargetRuleDraftValues>(baseline);
  const [validation, setValidation] = useState<string | null>(null);
  const [saveFailure, setSaveFailure] = useState<string | null>(null);
  const [previewEpoch, setPreviewEpoch] = useState(0);
  const [confirmedDraftKey, setConfirmedDraftKey] = useState<string | null>(null);

  const preview = useTargetRuleDraftPreview(draft, {
    enabled: canPreview && allowed,
    epoch: previewEpoch,
  });
  const recognisableDraft = preview.draftKey;

  const updateDraft = (change: (current: TargetRuleDraftValues) => TargetRuleDraftValues) => {
    setConfirmedDraftKey(null);
    setDraft(change);
  };

  // Profile options are a monitoring-config read; without it the picker stays
  // empty and the preview-denied notice explains the missing authority.
  const profiles = useMonitoringProfileOptions(canPreview);
  const names = useTargetRuleInventoryNames(targetRuleInventoryNameRequests(draft.match));
  const currentPreview = preview.status === "ready" ? preview.preview : null;
  const zeroMatch = currentPreview?.matched_host_count === 0;
  const zeroConfirmed = Boolean(zeroMatch && confirmedDraftKey === recognisableDraft);
  const canConfirmEmpty = preview.status === "ready" && zeroMatch;

  const mutation = useApiMutation({
    mutationFn: (body: TargetRuleWriteRequest) => {
      if (!can(editing ? "UPDATE" : "CREATE", "MONITORING", "entry")) throw new Error("Permission removed");
      return editing ? updateTargetRule(editing.id, body) : createTargetRule(body);
    },
    onSuccess: (rule: TargetRule) => {
      void invalidateMonitoringTargetRuleCaches(qc);
      qc.setQueryData(targetRuleDetailKey(rule.id), rule);
      void navigate(targetRuleDetailHref(rule.id));
    },
    onError: (error: ApiError) => {
      // The draft stays exactly as typed. A refused write also withdraws the
      // preview as authority: an unchanged draft is re-evaluated before the
      // operator may confirm a zero match again.
      setConfirmedDraftKey(null);
      setSaveFailure(t(saveFailureKey(error)));
      if (error.status === 400) setPreviewEpoch((current) => current + 1);
    },
  });

  const dirty = useMemo(
    () => targetRuleDraftKey(draft) !== targetRuleDraftKey(baseline),
    [baseline, draft],
  );

  const back = () => {
    if (mutation.isPending) return;
    void navigate(editing ? targetRuleDetailHref(editing.id) : targetRulesHref());
  };

  const submit = () => {
    if (!allowed || mutation.isPending) return;
    setValidation(null);
    setSaveFailure(null);
    if (draft.profile_ids.length === 0) {
      setValidation(t("observability.targetRules.profilesRequired"));
      return;
    }
    if (invalidTargetRuleUuidValues(draft.match).length > 0) {
      setValidation(t("observability.targetRules.invalidIdentity"));
      return;
    }
    if (preview.status !== "ready") return;
    const body: TargetRuleWriteRequest = {
      ...targetRuleDraftBody(draft),
      allow_empty: zeroConfirmed,
    };
    mutation.mutate(body);
  };

  return (
    <EntityEditorPage
      scope="routed"
      title={t(editing ? EDIT_RULE_TITLE_KEY : NEW_RULE_TITLE_KEY)}
      description={editing ? t("observability.targetRules.ruleLabel", { id: editing.id }) : undefined}
      onBack={back}
      backLabel={t("back")}
      onCancel={back}
      cancelLabel={t("cancel")}
      onSave={allowed ? submit : undefined}
      saveLabel={t(editing ? "save" : "create")}
      saving={mutation.isPending}
      saveDisabled={
        !allowed ||
        !canPreview ||
        mutation.isPending ||
        preview.status !== "ready" ||
        (zeroMatch && !zeroConfirmed)
      }
      dirty={dirty}
      dirtyMessage={t("editor.unsavedChanges")}
      error={
        !allowed || validation || saveFailure || !canPreview ? (
          <div role="alert" className="grid gap-1 text-sm text-status-warning">
            {!allowed && <p>{t("accessDenied.title")}</p>}
            {validation && <p>{validation}</p>}
            {saveFailure && <p>{saveFailure}</p>}
            {!canPreview && <p>{t("observability.targetRules.errors.profilesReadDenied")}</p>}
            {!canPreview && <p>{t("observability.targetRules.errors.previewDenied")}</p>}
          </div>
        ) : undefined
      }
    >
      <fieldset disabled={!allowed || mutation.isPending} className="grid min-w-0 gap-4">
        <FormSection title={t("observability.targetRules.detailsTitle")}>
          <FormField label={t("enabled")}>
            <Switch
              checked={draft.enabled}
              onCheckedChange={(checked) =>
                updateDraft((current) => ({ ...current, enabled: checked }))
              }
              aria-label={t("enabled")}
            />
          </FormField>
        </FormSection>

        <TargetRuleMatchFields
          match={draft.match}
          onChange={(match) => updateDraft((current) => ({ ...current, match }))}
          disabled={!allowed || mutation.isPending}
        />

        <FormSection
          title={t("observability.targetRules.profilesTitle")}
          description={t("observability.targetRules.profilesHint")}
        >
          <div className="grid min-w-0 gap-2">
            <FormField label={t("observability.profiles.profile")} required>
              <MultiSelect
                items={profiles.profiles.map((profile) => ({
                  id: profile.id,
                  label: profile.name || profile.id,
                  searchText: profile.slug,
                }))}
                value={draft.profile_ids}
                onValueChange={(profileIds) =>
                  updateDraft((current) => ({ ...current, profile_ids: profileIds }))
                }
                placeholder={t("observability.targetRules.profilesPlaceholder")}
                searchPlaceholder={t("search")}
                emptyText={
                  profiles.isError ? t("observability.targetRules.profilesUnavailable") : t("noResults")
                }
                disabled={!allowed || mutation.isPending || profiles.isError}
                aria-label={t("observability.targetRules.profilesTitle")}
              />
            </FormField>
            {profiles.isError && (
              <p className="text-xs text-status-warning">
                {t("observability.targetRules.profilesUnavailable")}
              </p>
            )}
          </div>
        </FormSection>

        {canPreview && (
          <TargetRulePreviewPanel
            preview={preview}
            resolveValue={names.resolve}
            zeroConfirmation={{
              checked: zeroConfirmed,
              onCheckedChange: (checked) => setConfirmedDraftKey(checked ? recognisableDraft : null),
            }}
            canConfirmEmpty={canConfirmEmpty && !mutation.isPending}
          />
        )}
      </fieldset>
    </EntityEditorPage>
  );
}

/**
 * Routed create/edit page of a monitoring target rule.
 *
 * The form only exists once the stored rule (or the empty create draft) is
 * known, so a save can never post a stale page: the draft state owns the whole
 * predicate and the ordered profile set.
 */
export default function TargetRuleEditor() {
  const { id } = useParams();
  const { t } = useTranslation();
  const { can } = usePermissions();
  const navigate = useNavigate();
  // The stored rule is a monitoring-config read; a blank create draft is not.
  const canReadMonitoring = can("READ", "MONITORING", "entry");
  const rule = useQuery({
    queryKey: targetRuleDetailKey(id ?? "new"),
    queryFn: () => getTargetRule(id!),
    enabled: Boolean(id) && canReadMonitoring,
  });
  const statePage = (content: ReactNode) => (
    <EntityEditorPage
      scope="routed"
      title={t(id ? EDIT_RULE_TITLE_KEY : NEW_RULE_TITLE_KEY)}
      onBack={() => void navigate(targetRulesHref())}
      backLabel={t("back")}
      cancelLabel={t("cancel")}
    >
      {content}
    </EntityEditorPage>
  );
  if (id && !canReadMonitoring) {
    return statePage(<PageState kind="error" title={t("accessDenied.title")} description={t("accessDenied.body")} />);
  }
  if (id && rule.isPending) return statePage(<PageState kind="loading" title={t("loading")} />);
  if (id && rule.error instanceof ApiError && rule.error.status === 403) {
    return statePage(<PageState kind="error" title={t("accessDenied.title")} description={t("accessDenied.body")} />);
  }
  if (id && rule.isError) {
    return statePage(
      <PageState
        kind="error"
        title={t("observability.entityLoadFailed")}
        action={
          <Button variant="outline" onClick={() => void rule.refetch()}>
            {t("retry")}
          </Button>
        }
      />,
    );
  }
  return (
    <RequireCapability check={p => p.can(id ? "UPDATE" : "CREATE", "MONITORING", "entry")}>
      <RuleForm key={id ?? "new"} editing={rule.data ?? null} />
    </RequireCapability>
  );
}
