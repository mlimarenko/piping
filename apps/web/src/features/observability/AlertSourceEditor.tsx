import { useState } from "react";
import { useNavigate, useParams } from "react-router";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@/shared/ui-primitives/button";
import { useApiMutation } from "@/shared/api/hooks";
import { ApiError } from "@/shared/api/client";
import { RequireCapability } from "@/shared/auth/permissions";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { notify } from "@/shared/lib/notifications";
import { Input } from "@/shared/ui-primitives/input";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import FormGrid from "@/shared/ui-shared/FormGrid";
import FormSelect from "@/shared/ui-shared/FormSelect";
import { Switch } from "@/shared/ui-primitives/switch";
import EntityEditorPage from "@/shared/ui-shared/EntityEditorPage";
import PageState from "@/shared/ui-shared/PageState";
import {
  createAlertSource,
  listAlertSources,
  listQuerySources,
  updateAlertSource,
  type AlertSourceItem,
  type AlertSourceListResponse,
  type AlertSourceRequest,
} from "@/features/observability/api";
import { isMonitoringAlertSourceType } from "./monitoringTaxonomy";
import MonitoringSourceFamilyField from "./MonitoringSourceFamilyField";
import NamedSecretField, {
  credentialBindingFailureKey,
  useCredentialBindingGate,
} from "./NamedSecretField";
import { ALERT_SOURCES_KEY, QUERY_SOURCES_KEY } from "./keys";
import {
  OBSERVABILITY_ENTITY_ROUTES,
  observabilityListHref,
  observabilityRecordHref,
} from "./observabilityRoutes";

interface DraftState {
  name: string;
  queryUrl: string;
  credentialRef: string;
  timeoutMs: string;
  sourceType: string;
  querySourceId: string;
  enabled: boolean;
}

const EMPTY_DRAFT: DraftState = {
  name: "",
  queryUrl: "",
  credentialRef: "",
  timeoutMs: "5000",
  sourceType: "alertmanager",
  querySourceId: "",
  enabled: true,
};

function draftFromItem(item: AlertSourceItem): DraftState {
  return {
    name: item.name,
    queryUrl: item.query_url ?? "",
    credentialRef: item.credential_ref ?? "",
    timeoutMs: String(item.timeout_ms),
    sourceType: item.source_type,
    querySourceId: item.query_source_id ?? "",
    enabled: item.enabled,
  };
}

const { base: ALERT_SOURCES_BASE, view: ALERT_SOURCES_VIEW } =
  OBSERVABILITY_ENTITY_ROUTES.alertSources;

const AlertSourceForm = ({ item }: { item: AlertSourceItem | null }) => {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const navigate = useNavigate();
  const qc = useQueryClient();
  const requiredAction = item ? "UPDATE" : "CREATE";
  const [baseline] = useState<DraftState>(() => (item ? draftFromItem(item) : EMPTY_DRAFT));
  const [draft, setDraft] = useState<DraftState>(baseline);
  const [checkingCredential, setCheckingCredential] = useState(false);
  const verifyCredentialBinding = useCredentialBindingGate();
  const mappingSources = useQuery({
    queryKey: QUERY_SOURCES_KEY,
    queryFn: () => listQuerySources(),
    enabled: draft.sourceType === "zabbix",
  });
  const zabbixSources = (mappingSources.data?.items ?? []).filter(
    (source) => source.source_type === "zabbix",
  );

  const back = () => {
    if (mutation.isPending || checkingCredential) return;
    void navigate(item ? observabilityRecordHref(ALERT_SOURCES_BASE, item.id) : observabilityListHref(ALERT_SOURCES_VIEW));
  };

  const set = <K extends keyof DraftState>(key: K, value: DraftState[K]) =>
    { if (!mutation.isPending && !checkingCredential) setDraft((prev) => ({ ...prev, [key]: value })); };

  const sourceUrlPlaceholder =
    draft.sourceType === "vmalert"
        ? "http://vmalert:8880/api/v1/alerts"
        : "http://alertmanager:9093/api/v2/alerts"; // allow: canonical-vocab

  const mutation = useApiMutation({
    mutationFn: (body: AlertSourceRequest) => {
      // Re-check at submit: the right can be revoked while the editor is open.
      if (!can(requiredAction, "MONITORING", "entry")) throw new Error("Permission removed");
      return item ? updateAlertSource(item.id, body) : createAlertSource(body);
    },
    onSuccess: (saved) => {
      qc.setQueryData<AlertSourceListResponse>(ALERT_SOURCES_KEY, (current) => {
        const items = current?.items ?? [];
        return items.some((row) => row.id === saved.id)
          ? { items: items.map((row) => (row.id === saved.id ? saved : row)), total: current?.total ?? items.length }
          : { items: [...items, saved], total: (current?.total ?? items.length) + 1 };
      });
      void qc.invalidateQueries({ queryKey: ALERT_SOURCES_KEY });
      notify(
        "success",
        item
          ? t("observability.alertSource.updated", { defaultValue: "Alert source updated" })
          : t("observability.alertSource.created", { defaultValue: "Alert source created" }),
      );
    },
    onError: (err: ApiError) => notify("error", err.message),
  });

  const submit = () => {
    if (!canSubmit) return;
    setCheckingCredential(true);
    void (async () => {
      try {
        const verdict = await verifyCredentialBinding(baseline.credentialRef, draft.credentialRef);
        const failureKey = credentialBindingFailureKey(verdict);
        if (failureKey) {
          notify("error", t(failureKey));
          return;
        }
        mutation.mutate({
          name: draft.name.trim(),
          query_url: draft.sourceType === "zabbix" ? null : draft.queryUrl.trim(),
          credential_ref: draft.credentialRef.trim() || null,
          timeout_ms: Number.parseInt(draft.timeoutMs, 10) || 5000,
          source_type: isMonitoringAlertSourceType(draft.sourceType) ? draft.sourceType : "alertmanager",
          query_source_id: draft.sourceType === "zabbix" ? draft.querySourceId || null : null,
          enabled: draft.enabled,
        }, { onSuccess: (saved) => { void navigate(observabilityRecordHref(ALERT_SOURCES_BASE, saved.id)); } });
      } finally {
        setCheckingCredential(false);
      }
    })();
  };

  const canSubmit = !!draft.name.trim() && (draft.sourceType === "zabbix" || !!draft.queryUrl.trim()) && !mutation.isPending &&
    !checkingCredential &&
    (draft.sourceType !== "zabbix" || !draft.enabled ||
      (!mappingSources.isError && zabbixSources.some((source) => source.id === draft.querySourceId && source.enabled)));

  return (
    <EntityEditorPage scope="routed"
      dirtyMessage={t("editor.unsavedChanges")}
      title={t(item ? "observability.alertSource.editTitle" : "observability.alertSource.createTitle")}
      description={t("observability.alertSource.dialogDescription", {
        defaultValue: "An alerting backend Piping pulls active alerts from.",
      })}
      onBack={back}
      backLabel={t("back")}
      onCancel={back}
      cancelLabel={t("cancel")}
      onSave={submit}
      saveLabel={item ? t("save") : t("create")}
      saving={mutation.isPending || checkingCredential}
      saveDisabled={!canSubmit}
      dirty={JSON.stringify(draft) !== JSON.stringify(baseline)}
    >
      <fieldset disabled={mutation.isPending || checkingCredential} className="min-w-0">
        <FormGrid className="gap-4 sm:grid-cols-2">
        <FormField
          htmlFor="alert-source-name"
          label={t("observability.alertSource.name", { defaultValue: "Name" })}
          required
        >
          <Input
            id="alert-source-name"
            className="text-sm"
            value={draft.name}
            onChange={(e) => set("name", e.target.value)}
          />
        </FormField>

        <MonitoringSourceFamilyField
          kind="alerts"
          value={draft.sourceType}
          disabled={mutation.isPending || checkingCredential}
          onValueChange={(v) => set("sourceType", v)}
        />

        {draft.sourceType === "zabbix" && (
          <FormSelect
            label={t("observability.alertSource.hostMappingSource")}
            required={draft.enabled}
            value={draft.querySourceId}
            onValueChange={(value) => set("querySourceId", value)}
            options={zabbixSources.map((source) => ({
              value: source.id,
              label: `${source.name} (${source.slug})${source.enabled ? "" : ` — ${t("observability.alertSource.mappingDisabled")}`}`,
              disabled: !source.enabled && source.id !== draft.querySourceId,
            }))}
            placeholder={t("observability.alertSource.hostMappingPlaceholder")}
            disabled={mappingSources.isPending || mappingSources.isError}
            error={mappingSources.isError ? t("observability.alertSource.hostMappingError") : undefined}
            help={item && !draft.querySourceId
              ? t("observability.alertSource.hostMappingReconfigure")
              : zabbixSources.length === 0 && !mappingSources.isPending && !mappingSources.isError
                ? t("observability.alertSource.hostMappingEmpty")
                : t("observability.alertSource.hostMappingEndpointHint")}
          />
        )}

        {draft.sourceType !== "zabbix" && <FormField
          label={t("observability.alertSource.url", { defaultValue: "Alerts URL" })}
          htmlFor="alert-source-url"
          required
          help={
            draft.sourceType === "vmalert"
                ? t("observability.alertSource.vmalertUrlHint", {
                    defaultValue: "Use the vmalert active-alerts endpoint, usually /api/v1/alerts.",
                  })
                : t("observability.alertSource.alertmanagerUrlHint", {
                    defaultValue:
                      "Use the Alertmanager active-alerts endpoint, usually /api/v2/alerts.", // allow: canonical-vocab
                  })
          }
        >
          <FormFieldControl><Input
            className="text-sm font-mono"
            value={draft.queryUrl}
            id="alert-source-url"
            onChange={(e) => set("queryUrl", e.target.value)}
            placeholder={sourceUrlPlaceholder}
          /></FormFieldControl>
        </FormField>}

        <NamedSecretField
          id="alert-source-credential"
          value={draft.credentialRef}
          onChange={(next) => set("credentialRef", next)}
          disabled={mutation.isPending || checkingCredential}
        />

        <FormField
          label={t("observability.alertSource.timeout", { defaultValue: "Timeout (ms)" })}
          htmlFor="alert-source-timeout"
        >
          <Input
            type="number"
            min={100}
            className="text-sm text-center font-mono"
            value={draft.timeoutMs}
            id="alert-source-timeout"
            onChange={(e) => set("timeoutMs", e.target.value)}
          />
        </FormField>

        <label className="flex items-center justify-between gap-4 py-2">
          <span className="text-sm font-medium">
            {t("observability.alertSource.enabled", { defaultValue: "Enabled" })}
          </span>
          <Switch checked={draft.enabled} onCheckedChange={(v) => set("enabled", v)} />
        </label>
        </FormGrid>
      </fieldset>
    </EntityEditorPage>
  );
};

/**
 * Routed create/edit page for an alert source: `/observability/alert-sources/new`
 * and `/observability/alert-sources/:id/edit`.
 */
const AlertSourceEditor = () => {
  const { id } = useParams();
  const { t } = useTranslation();
  const navigate = useNavigate();
  // Create needs no collection read: the form starts empty and only the submit
  // route decides availability. Edit still resolves its record through the
  // actual backend list read.
  const query = useQuery({
    queryKey: ALERT_SOURCES_KEY,
    queryFn: () => listAlertSources(),
    enabled: !!id,
  });
  const item = query.data?.items.find(candidate => candidate.id === id) ?? null;
  if (id && (query.isPending || query.isError || !item)) {
    const denied = query.isError && query.error instanceof ApiError && query.error.status === 403;
    return <EntityEditorPage scope="routed"
      title={t(id ? "observability.alertSource.editTitle" : "observability.alertSource.createTitle")}
      onBack={() => { void navigate(observabilityListHref(ALERT_SOURCES_VIEW)); }}
      backLabel={t("back")} cancelLabel={t("cancel")}>
      <PageState kind={query.isPending ? "loading" : query.isError ? "error" : "empty"}
        title={denied ? t("accessDenied.title") : t(query.isPending ? "loading" : query.isError ? "observability.entityLoadFailed" : "observability.entityNotFound")}
        description={denied ? t("accessDenied.body") : undefined}
        action={query.isError && !denied ? <Button variant="outline" onClick={() => { void query.refetch(); }}>{t("retry")}</Button> : undefined} />
    </EntityEditorPage>;
  }

  return (
    <RequireCapability check={(p) => p.can(id ? "UPDATE" : "CREATE", "MONITORING", "entry")}>
      <AlertSourceForm key={id ?? "new"} item={item} />
    </RequireCapability>
  );
};

export default AlertSourceEditor;
