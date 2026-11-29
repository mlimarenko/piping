import { useId, useState } from "react";
import { useTranslation } from "react-i18next";
import { ssoFieldLabelKey } from "../../ssoFormFields";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useApiMutation } from "@/shared/api/hooks";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { AccessDenied } from "@/shared/auth/permissions";
import SurfaceCard, { SurfaceCardContent } from "@/shared/ui-shared/SurfaceCard";
import PageState from "@/shared/ui-shared/PageState";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { Switch } from "@/shared/ui-primitives/switch";
import FormField from "@/shared/ui-shared/FormField";
import FormGrid from "@/shared/ui-shared/FormGrid";
import { Loader2, Play, RefreshCw, Save } from "lucide-react";
import { notify } from "@/shared/lib/notifications";
import { getSsoConfig, testSsoConnection, updateSsoConfig } from "@/features/access-control/api";
import { ApiError } from "@/shared/api/client";
import type { SsoConfig } from "@/shared/api/types";

interface SsoConfigEditorProps {
  initial: SsoConfig;
  saving: boolean;
  testing: boolean;
  refreshing: boolean;
  canSave: boolean;
  canTest: boolean;
  onSave: (payload: Partial<SsoConfig>) => void;
  onTest: () => void;
  onRefresh: () => void;
}

/**
 * SSO config form. The draft is seeded from the fetched config via the
 * `initial` prop and lives in local state. The parent remounts this component
 * (via a `key` keyed on the query's `dataUpdatedAt`) whenever fresh server data
 * lands, which re-seeds the draft and clears the secret-dirty flag — the same
 * behavior the previous useEffect-based sync produced, without setState-in-effect.
 *
 * Without UPDATE on KEYCLOAK the same form is rendered read-only: values stay
 * visible and copyable, but no control accepts a change and no save is offered.
 */
const SsoConfigEditor = ({
  initial,
  saving,
  testing,
  refreshing,
  canSave,
  canTest,
  onSave,
  onTest,
  onRefresh,
}: SsoConfigEditorProps) => {
  const { t } = useTranslation();
  const fieldId = useId();
  const readOnly = !canSave;
  const [form, setForm] = useState<SsoConfig>(() => ({ ...initial, clientSecret: "" }));
  const [secretDirty, setSecretDirty] = useState(false);

  const setField = <K extends keyof SsoConfig>(key: K, value: SsoConfig[K]) => {
    if (readOnly) return;
    setForm((prev) => ({ ...prev, [key]: value }));
  };

  const handleSave = () => {
    if (readOnly) return;
    const payload: Partial<SsoConfig> = {
      enabled: form.enabled,
      issuerUrl: form.issuerUrl,
      clientId: form.clientId,
      redirectUrl: form.redirectUrl,
      scopes: form.scopes,
      groupClaim: form.groupClaim,
      // Carry the non-UI fields through unchanged so a save never resets them.
      provisioningMode: form.provisioningMode,
      clientSecretEnabled: form.clientSecretEnabled,
    };
    if (secretDirty) payload.clientSecret = form.clientSecret;
    onSave(payload);
  };

  return (
    <>
      <FormGrid className="grid-cols-1 gap-4 sm:grid-cols-2">
        <div className="sm:col-span-2 flex items-center justify-between">
          <label htmlFor={`${fieldId}-enabled`} className="text-sm font-medium">{t("accessControl.sso.enabled")}</label>
          <Switch
            id={`${fieldId}-enabled`}
            checked={form.enabled}
            disabled={readOnly}
            onCheckedChange={(v) => setField("enabled", v)}
          />
        </div>
        <FormField label={t(ssoFieldLabelKey("issuerUrl"))} htmlFor={`${fieldId}-issuer`}>
          <Input
            id={`${fieldId}-issuer`}
            placeholder="https://…"
            readOnly={readOnly}
            value={form.issuerUrl}
            onChange={(e) => setField("issuerUrl", e.target.value)}
          />
        </FormField>
        <FormField label={t(ssoFieldLabelKey("clientId"))} htmlFor={`${fieldId}-client`}>
          <Input
            id={`${fieldId}-client`}
            readOnly={readOnly}
            value={form.clientId}
            onChange={(e) => setField("clientId", e.target.value)}
          />
        </FormField>
        <FormField label={t(ssoFieldLabelKey("clientSecret"))} htmlFor={`${fieldId}-secret`}>
          <Input
            id={`${fieldId}-secret`}
            type="password"
            readOnly={readOnly}
            placeholder={form.enabled ? t("userSettings.credentialUnchanged") : "••••••"}
            value={form.clientSecret ?? ""}
            onChange={(e) => {
              if (readOnly) return;
              setField("clientSecret", e.target.value);
              setSecretDirty(true);
            }}
          />
        </FormField>
        <FormField label={t(ssoFieldLabelKey("redirectUri"))} htmlFor={`${fieldId}-redirect`}>
          <Input
            id={`${fieldId}-redirect`}
            readOnly
            value={form.redirectUrl ?? ""}
          />
        </FormField>
        <FormField label={t(ssoFieldLabelKey("scopes"))} htmlFor={`${fieldId}-scopes`}>
          <Input
            id={`${fieldId}-scopes`}
            readOnly={readOnly}
            value={form.scopes}
            onChange={(e) => setField("scopes", e.target.value)}
          />
        </FormField>
        <FormField label={t(ssoFieldLabelKey("groupClaim"))} htmlFor={`${fieldId}-claim`}>
          <Input
            id={`${fieldId}-claim`}
            readOnly={readOnly}
            value={form.groupClaim}
            onChange={(e) => setField("groupClaim", e.target.value)}
          />
        </FormField>
      </FormGrid>
      <div className="flex flex-wrap gap-2 mt-4">
        {canSave && (
          <Button
            className="gap-1"
            onClick={handleSave}
            disabled={saving}
          >
            {saving ? (
              <Loader2 className="animate-spin" />
            ) : (
              <>
                <Save /> {t("save")}
              </>
            )}
          </Button>
        )}
        <Button
          variant="outline"
          className="gap-1"
          onClick={() => { if (canTest) onTest(); }}
          disabled={testing || !canTest}
        >
          {testing ? (
            <Loader2 className="animate-spin" />
          ) : (
            <>
              <Play /> {t("inventory.sync.testConnection")}
            </>
          )}
        </Button>
        <Button
          variant="outline"
          className="gap-1"
          onClick={onRefresh}
          disabled={refreshing}
        >
          <RefreshCw className={refreshing ? "animate-spin" : undefined} />{" "}
          {t("refresh")}
        </Button>
      </div>
      {!canTest && <p className="mt-2 text-sm text-muted-foreground">{t("accessControl.sso.testDenied")}</p>}
    </>
  );
};

const AccessSSO = () => {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const { can } = usePermissions();
  const canSave = can("UPDATE", "KEYCLOAK", "entry");
  const ssoQuery = useQuery({
    queryKey: ["access", "sso"],
    queryFn: () => getSsoConfig(),
  });

  const saveMutation = useApiMutation({
    mutationFn: (body: Partial<SsoConfig>) => updateSsoConfig(body),
    onSuccess: () => {
      notify("success", t("inventory.sync.configSaved"));
      void qc.invalidateQueries({ queryKey: ["access", "sso"] });
    },
    onError: (err: ApiError) => notify("error", err.message || t("inventory.sync.saveFailed")),
  });

  const testMutation = useApiMutation({
    mutationFn: () => {
      if (ssoQuery.data?.canTestConnection !== true) throw new Error("Permission removed");
      return testSsoConnection();
    },
    onSuccess: (result) => {
      if (result.ok) notify("success", t("inventory.sync.connectionSuccessful"));
      else notify("error", result.message || t("inventory.sync.connectionFailed"));
    },
    onError: (err: ApiError) => notify("error", err.message || t("inventory.sync.validationFailed")),
  });

  if (ssoQuery.error instanceof ApiError && ssoQuery.error.status === 403) return <AccessDenied />;
  if (ssoQuery.isError) return <PageState kind="error" title={t("dataTable.errorTitle")}
    action={<Button variant="outline" onClick={() => { void ssoQuery.refetch(); }}>{t("retry")}</Button>} />;

  const configKey = ssoQuery.data ? JSON.stringify({ ...ssoQuery.data, canTestConnection: undefined }) : "pending";
  return (
    <SurfaceCard>
      <SurfaceCardContent>
      {ssoQuery.isPending ? (
        <PageState kind="loading" title={t("loading")} />
      ) : (
        <SsoConfigEditor
          // Remount (re-seed the draft) only when the fetched config content
          // actually changes — mirrors the prior `useEffect(..., [ssoQuery.data])`
          // which re-seeded on data-reference change (TanStack structural sharing
          // keeps the reference stable when a refetch returns identical data).
          key={configKey}
          initial={ssoQuery.data}
          saving={saveMutation.isPending}
          testing={testMutation.isPending}
          refreshing={ssoQuery.isFetching}
          canSave={canSave}
          canTest={ssoQuery.data.canTestConnection}
          onSave={(payload) => { if (can("UPDATE", "KEYCLOAK", "entry")) saveMutation.mutate(payload); }}
          onTest={() => { if (ssoQuery.data.canTestConnection) testMutation.mutate(); }}
          onRefresh={() => ssoQuery.refetch()}
        />
      )}
      </SurfaceCardContent>
    </SurfaceCard>
  );
};

export default AccessSSO;
