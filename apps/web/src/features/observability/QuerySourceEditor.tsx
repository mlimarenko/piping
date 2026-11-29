import { useState } from "react";
import { useNavigate, useParams } from "react-router";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { z } from "zod";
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
import FormSection from "@/shared/ui-shared/FormSection";
import { Switch } from "@/shared/ui-primitives/switch";
import EntityEditorPage from "@/shared/ui-shared/EntityEditorPage";
import PageState from "@/shared/ui-shared/PageState";
import {
  createQuerySource,
  listQuerySources,
  updateQuerySource,
  type QuerySourceItem,
  type QuerySourceListResponse,
  type QuerySourceRequest,
} from "@/features/observability/api";
import { isMonitoringSourceType } from "./monitoringTaxonomy";
import MonitoringSourceFamilyField from "./MonitoringSourceFamilyField";
import NamedSecretField, {
  credentialBindingFailureKey,
  useCredentialBindingGate,
} from "./NamedSecretField";
import { QUERY_SOURCES_KEY, invalidateInspectorMetricCaches } from "./keys";
import {
  OBSERVABILITY_ENTITY_ROUTES,
  observabilityListHref,
  observabilityRecordHref,
} from "./observabilityRoutes";

function slugify(value: string): string {
  return value
    .toLowerCase()
    .trim()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

const privateIpSchema = z.union([z.ipv4(), z.ipv6()]);

function configuredPrivateIps(value: unknown): string[] {
  if (typeof value === "string") return value.trim() ? [value.trim()] : [];
  return Array.isArray(value) ? value.flatMap(configuredPrivateIps) : [];
}

interface DraftState {
  name: string;
  slug: string;
  slugTouched: boolean;
  queryUrl: string;
  credentialRef: string;
  allowedPrivateIps: string;
  timeoutMs: string;
  sourceType: string;
  enabled: boolean;
  hostMatch: "host_name" | "host_address" | "host_id";
  zabbixHost: string;
  zabbixHostId: string;
  zabbixGroupIds: string;
  monitoredOnly: boolean;
  maxAgeSeconds: string;
  unrelatedOptions: Record<string, unknown>;
}

const EMPTY_DRAFT: DraftState = {
  name: "",
  slug: "",
  slugTouched: false,
  queryUrl: "",
  credentialRef: "",
  allowedPrivateIps: "",
  timeoutMs: "5000",
  sourceType: "prometheus",
  enabled: true,
  hostMatch: "host_name",
  zabbixHost: "",
  zabbixHostId: "",
  zabbixGroupIds: "",
  monitoredOnly: true,
  maxAgeSeconds: "300",
  unrelatedOptions: {},
};

function draftFromItem(item: QuerySourceItem): DraftState {
  const options =
    item.options && typeof item.options === "object" && !Array.isArray(item.options)
      ? { ...(item.options as Record<string, unknown>) }
      : {};

  const hostMatch =
    options.host_match === "host_address" || options.host_match === "host_id"
      ? options.host_match
      : "host_name";
  const zabbixHost = typeof options.zabbix_host === "string" ? options.zabbix_host : "";
  const zabbixHostId = typeof options.zabbix_hostid === "string" ? options.zabbix_hostid : "";
  const zabbixGroupIds = Array.isArray(options.zabbix_groupids)
    ? options.zabbix_groupids.map(String).join(", ")
    : "";
  const monitoredOnly =
    typeof options.monitored_only === "boolean" ? options.monitored_only : true;
  const maxAgeSeconds =
    typeof options.max_age_seconds === "number" ? String(options.max_age_seconds) : "300";
  const ssrfOptions = options.ssrf && typeof options.ssrf === "object" && !Array.isArray(options.ssrf)
    ? { ...(options.ssrf as Record<string, unknown>) }
    : null;
  const allowedPrivateIps = [...new Set([
    ...configuredPrivateIps(options.allow_private_ips),
    ...configuredPrivateIps(ssrfOptions?.allow_private_ips),
  ])].join(", ");

  const unrelatedOptions = { ...options };
  delete unrelatedOptions.allow_private_ips;
  if (ssrfOptions) {
    delete ssrfOptions.allow_private_ips;
    if (Object.keys(ssrfOptions).length) unrelatedOptions.ssrf = ssrfOptions;
    else delete unrelatedOptions.ssrf;
  }
  delete unrelatedOptions.host_match;
  delete unrelatedOptions.zabbix_host;
  delete unrelatedOptions.zabbix_hostid;
  delete unrelatedOptions.zabbix_groupids;
  delete unrelatedOptions.monitored_only;
  delete unrelatedOptions.max_age_seconds;
  delete unrelatedOptions.auth_mode;
  delete unrelatedOptions.token;
  delete unrelatedOptions.api_token;
  delete unrelatedOptions.password;
  delete unrelatedOptions.auth;
  delete unrelatedOptions.authorization;

  return {
    name: item.name,
    slug: item.slug,
    slugTouched: true,
    queryUrl: item.query_url,
    credentialRef: item.credential_ref ?? "",
    allowedPrivateIps,
    timeoutMs: String(item.timeout_ms),
    sourceType: item.source_type,
    enabled: item.enabled,
    hostMatch,
    zabbixHost,
    zabbixHostId,
    zabbixGroupIds,
    monitoredOnly,
    maxAgeSeconds,
    unrelatedOptions,
  };
}

const { base: QUERY_SOURCES_BASE, view: QUERY_SOURCES_VIEW } =
  OBSERVABILITY_ENTITY_ROUTES.querySources;

const QuerySourceForm = ({ item }: { item: QuerySourceItem | null }) => {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const navigate = useNavigate();
  const qc = useQueryClient();
  const requiredAction = item ? "UPDATE" : "CREATE";
  const [baseline] = useState<DraftState>(() => (item ? draftFromItem(item) : EMPTY_DRAFT));
  const [draft, setDraft] = useState<DraftState>(baseline);
  const [checkingCredential, setCheckingCredential] = useState(false);
  const verifyCredentialBinding = useCredentialBindingGate();

  const back = () => {
    if (mutation.isPending || checkingCredential) return;
    void navigate(item ? observabilityRecordHref(QUERY_SOURCES_BASE, item.id) : observabilityListHref(QUERY_SOURCES_VIEW));
  };

  const set = <K extends keyof DraftState>(key: K, value: DraftState[K]) =>
    { if (!mutation.isPending && !checkingCredential) setDraft((prev) => ({ ...prev, [key]: value })); };

  const effectiveSlug = draft.slugTouched ? draft.slug : slugify(draft.name);

  const sourceUrlPlaceholder =
    draft.sourceType === "zabbix"
      ? "https://zabbix.example/api_jsonrpc.php"
      : "http://victoriametrics:8428/api/v1/query";

  const maxAgeNum = draft.maxAgeSeconds.trim() ? Number(draft.maxAgeSeconds) : 300;
  const maxAgeValid =
    Number.isInteger(maxAgeNum) && maxAgeNum >= 30 && maxAgeNum <= 86400;

  const groupIds = draft.zabbixGroupIds.trim()
    ? draft.zabbixGroupIds.split(",").map((value) => value.trim())
    : [];
  const groupIdsValid =
    groupIds.every((value) => /^\d+$/.test(value) && BigInt(value) > 0n && BigInt(value) <= 18446744073709551615n);
  const allowedPrivateIps = draft.allowedPrivateIps.split(/[,\s]+/).filter(Boolean);
  const privateIpsValid = !draft.allowedPrivateIps.trim()
    || (allowedPrivateIps.length > 0 && allowedPrivateIps.every((ip) => privateIpSchema.safeParse(ip).success));

  const mutation = useApiMutation({
    mutationFn: (body: QuerySourceRequest) => {
      // Re-check at submit: the right can be revoked while the editor is open.
      if (!can(requiredAction, "MONITORING", "entry")) throw new Error("Permission removed");
      return item ? updateQuerySource(item.id, body) : createQuerySource(body);
    },
    onSuccess: (saved) => {
      qc.setQueryData<QuerySourceListResponse>(QUERY_SOURCES_KEY, (current) => {
        const items = current?.items ?? [];
        return items.some((row) => row.id === saved.id)
          ? { items: items.map((row) => (row.id === saved.id ? saved : row)), total: current?.total ?? items.length }
          : { items: [...items, saved], total: (current?.total ?? items.length) + 1 };
      });
      void qc.invalidateQueries({ queryKey: QUERY_SOURCES_KEY });
      invalidateInspectorMetricCaches(qc);
      notify(
        "success",
        item
          ? t("observability.source.updated", { defaultValue: "Source updated" })
          : t("observability.source.created", { defaultValue: "Source created" }),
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
        const options: Record<string, unknown> = { ...draft.unrelatedOptions };
        if (allowedPrivateIps.length) options.allow_private_ips = [...new Set(allowedPrivateIps)];
        if (draft.sourceType === "zabbix") {
          options.host_match = draft.hostMatch;
          if (draft.zabbixHost.trim()) {
            options.zabbix_host = draft.zabbixHost.trim();
          } else {
            delete options.zabbix_host;
          }
          if (draft.zabbixHostId.trim()) {
            options.zabbix_hostid = draft.zabbixHostId.trim();
          } else {
            delete options.zabbix_hostid;
          }
          if (groupIds.length > 0) {
            options.zabbix_groupids = [...new Set(groupIds)];
          } else {
            delete options.zabbix_groupids;
          }
          options.monitored_only = draft.monitoredOnly;
          options.max_age_seconds = maxAgeNum;
          options.auth_mode = "bearer";
        }

        mutation.mutate({
          name: draft.name.trim(),
          slug: effectiveSlug,
          query_url: draft.queryUrl.trim(),
          credential_ref: draft.credentialRef.trim() || null,
          timeout_ms: Number.parseInt(draft.timeoutMs, 10) || 5000,
          source_type: isMonitoringSourceType(draft.sourceType) ? draft.sourceType : "prometheus",
          options,
          enabled: draft.enabled,
        }, { onSuccess: (saved) => { void navigate(observabilityRecordHref(QUERY_SOURCES_BASE, saved.id)); } });
      } finally {
        setCheckingCredential(false);
      }
    })();
  };

  const canSubmit =
    !!draft.name.trim() &&
    !!effectiveSlug &&
    !!draft.queryUrl.trim() &&
    privateIpsValid &&
    (draft.sourceType !== "zabbix" || (maxAgeValid && groupIdsValid)) &&
    !mutation.isPending &&
    !checkingCredential;

  return (
    <EntityEditorPage scope="routed"
      dirtyMessage={t("editor.unsavedChanges")}
      title={t(item ? "observability.source.editTitle" : "observability.source.createTitle")}
      description={t("observability.source.dialogDescription", {
        defaultValue: "A backend that serves metric values for inspectors.",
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
      <fieldset disabled={mutation.isPending || checkingCredential} className="grid min-w-0 gap-4">
        <FormGrid className="gap-4 sm:grid-cols-2">
          <FormField
            htmlFor="query-source-name"
            label={t("observability.source.name", { defaultValue: "Name" })}
            required
          >
            <Input
              id="query-source-name"
              value={draft.name}
              onChange={(e) => set("name", e.target.value)}
            />
          </FormField>
          <FormField
            label={t("observability.source.slug", { defaultValue: "Slug" })}
            htmlFor="query-source-slug"
            required
          >
            <Input
              className="font-mono"
              value={effectiveSlug}
              id="query-source-slug"
              onChange={(e) => {
                set("slug", e.target.value);
                set("slugTouched", true);
              }}
            />
          </FormField>
        </FormGrid>

        <MonitoringSourceFamilyField
          value={draft.sourceType}
          disabled={mutation.isPending || checkingCredential}
          onValueChange={(v) => set("sourceType", v)}
          isValueDisabled={(type) => item?.source_type === "zabbix"
            ? type !== "zabbix"
            : !!item && type === "zabbix"}
        />

        <FormField
          label={t("observability.source.url", { defaultValue: "Query URL" })}
          htmlFor="query-source-url"
          required
          help={
            item?.source_type === "zabbix"
              ? t("observability.source.zabbixEndpointImmutable")
              : draft.sourceType === "zabbix"
              ? t("observability.source.zabbixUrlHint", {
                  defaultValue:
                    "Use the Zabbix JSON-RPC endpoint without userinfo, query parameters, or fragments. Put credentials in the named-secret field.",
                })
              : t("observability.source.promqlUrlHint", {
                  defaultValue:
                    "Use a Prometheus-compatible /api/v1/query endpoint without userinfo, query parameters, or fragments. Put credentials in the named-secret field.",
                })
          }
        >
          <FormFieldControl><Input
            className="text-sm font-mono"
            value={draft.queryUrl}
            id="query-source-url"
            disabled={item?.source_type === "zabbix"}
            onChange={(e) => set("queryUrl", e.target.value)}
            placeholder={sourceUrlPlaceholder}
          /></FormFieldControl>
        </FormField>

        <NamedSecretField
          id="query-source-credential"
          value={draft.credentialRef}
          onChange={(next) => set("credentialRef", next)}
          disabled={mutation.isPending || checkingCredential}
        />

        <FormField
          htmlFor="query-source-private-ips"
          label={t("observability.source.allowedPrivateIps")}
          help={t("observability.source.allowedPrivateIpsHint")}
          error={!privateIpsValid ? t("observability.source.allowedPrivateIpsInvalid") : undefined}
        >
          <FormFieldControl><Input
            id="query-source-private-ips"
            value={draft.allowedPrivateIps}
            onChange={(event) => set("allowedPrivateIps", event.target.value)}
            placeholder="10.0.0.10, fd00::10"
            className="font-mono text-sm"
          /></FormFieldControl>
        </FormField>

        {draft.sourceType === "zabbix" && (
          <FormSection
            title={t("observability.source.zabbixSection", { defaultValue: "Zabbix options" })}
            description={t("observability.source.zabbixSectionHint", {
              defaultValue:
                "Connection parameters, host mapping, and data freshness rules for this Zabbix instance.",
            })}
            contentClassName="grid gap-4"
          >
            <FormGrid className="gap-4 sm:grid-cols-2">
              <FormSelect
                disabled={mutation.isPending}
                label={t("observability.source.hostMatch", { defaultValue: "Host match" })}
                value={draft.hostMatch}
                onValueChange={(v) => set("hostMatch", v)}
                options={[
                  {
                    value: "host_name",
                    label: t("observability.source.hostMatchOptions.host_name", {
                      defaultValue: "Object name / Hostname",
                    }),
                  },
                  {
                    value: "host_address",
                    label: t("observability.source.hostMatchOptions.host_address", {
                      defaultValue: "Interface IP address",
                    }),
                  },
                  {
                    value: "host_id",
                    label: t("observability.source.hostMatchOptions.host_id", {
                      defaultValue: "Piping object ID",
                    }),
                  },
                ]}
                help={t("observability.source.hostMatchHint", {
                  defaultValue: "How Piping matches inventory objects to Zabbix hosts.",
                })}
              />
              <FormField
                label={t("observability.source.maxAgeSeconds", {
                  defaultValue: "Max sample age (seconds)",
                })}
                htmlFor="zabbix-max-age"
                error={
                  !maxAgeValid
                    ? t("observability.source.maxAgeSecondsInvalid", {
                        defaultValue: "Max age must be an integer between 30 and 86400 seconds.",
                      })
                    : undefined
                }
                help={t("observability.source.maxAgeSecondsHint", {
                  defaultValue: "Maximum age of a current sample in seconds (30..86400, default 300).",
                })}
              >
                <FormFieldControl><Input
                  id="zabbix-max-age"
                  type="number"
                  min={30}
                  max={86400}
                  className="text-sm font-mono"
                  value={draft.maxAgeSeconds}
                  onChange={(e) => set("maxAgeSeconds", e.target.value)}
                  placeholder="300"
                /></FormFieldControl>
              </FormField>

              <FormField
                label={t("observability.source.hostTemplate", {
                  defaultValue: "Host template (optional)",
                })}
                htmlFor="zabbix-host-template"
                help={t("observability.source.hostTemplateHint", {
                  defaultValue:
                    "Template string. $host, $host_name, $host_address, and $host_id are replaced with target identity.",
                })}
              >
                <FormFieldControl><Input
                  id="zabbix-host-template"
                  className="text-sm font-mono"
                  value={draft.zabbixHost}
                  onChange={(e) => set("zabbixHost", e.target.value)}
                  placeholder="$host"
                /></FormFieldControl>
              </FormField>
            </FormGrid>

            <FormGrid className="gap-4 sm:grid-cols-2">
              <FormField
                label={t("observability.source.explicitHostId", {
                  defaultValue: "Explicit Zabbix host ID (optional)",
                })}
                htmlFor="zabbix-explicit-hostid"
                help={t("observability.source.explicitHostIdHint", {
                  defaultValue:
                    "Static Zabbix host ID or template; use static IDs only for sources assigned to a single host.",
                })}
              >
                <FormFieldControl><Input
                  id="zabbix-explicit-hostid"
                  className="text-sm font-mono"
                  value={draft.zabbixHostId}
                  onChange={(e) => set("zabbixHostId", e.target.value)}
                  placeholder="10084"
                /></FormFieldControl>
              </FormField>

              <FormField
                label={t("observability.source.groupIds", {
                  defaultValue: "Zabbix host group IDs (optional)",
                })}
                htmlFor="zabbix-group-ids"
                error={
                  !groupIdsValid
                    ? t("observability.source.groupIdsInvalid", {
                        defaultValue: "Group IDs must be positive integers separated by commas.",
                      })
                    : undefined
                }
                help={t("observability.source.groupIdsHint", {
                  defaultValue: "Comma-separated Zabbix host group IDs to restrict host searches.",
                })}
              >
                <FormFieldControl><Input
                  id="zabbix-group-ids"
                  className="text-sm font-mono"
                  value={draft.zabbixGroupIds}
                  onChange={(e) => set("zabbixGroupIds", e.target.value)}
                  placeholder="2, 4"
                /></FormFieldControl>
              </FormField>
            </FormGrid>

            <label className="flex items-center justify-between gap-4 py-2">
              <div className="grid gap-0.5">
                <span className="text-sm font-medium">
                  {t("observability.source.monitoredOnly", { defaultValue: "Monitored hosts only" })}
                </span>
                <span className="text-xs text-muted-foreground">
                  {t("observability.source.monitoredOnlyHint", {
                    defaultValue: "Restricts item lookup to enabled items on monitored hosts.",
                  })}
                </span>
              </div>
              <Switch checked={draft.monitoredOnly} onCheckedChange={(v) => set("monitoredOnly", v)} />
            </label>
          </FormSection>
        )}

        <FormField
          label={t("observability.source.timeout", { defaultValue: "Timeout (ms)" })}
          htmlFor="query-source-timeout"
        >
          <Input
            type="number"
            className="text-sm text-center font-mono"
            value={draft.timeoutMs}
            id="query-source-timeout"
            onChange={(e) => set("timeoutMs", e.target.value)}
          />
        </FormField>

        <label className="flex items-center justify-between gap-4 py-2">
          <span className="text-sm font-medium">
            {t("observability.source.enabled", { defaultValue: "Enabled" })}
          </span>
          <Switch checked={draft.enabled} onCheckedChange={(v) => set("enabled", v)} />
        </label>
      </fieldset>
    </EntityEditorPage>
  );
};

/**
 * Routed create/edit page for a query source: `/observability/sources/new` and
 * `/observability/sources/:id/edit`, mirroring the connection-config editor.
 */
const QuerySourceEditor = () => {
  const { id } = useParams();
  const { t } = useTranslation();
  const navigate = useNavigate();
  // Create needs no collection read: the form starts empty and only the submit
  // route decides availability. Edit still resolves its record through the
  // actual backend list read.
  const query = useQuery({
    queryKey: QUERY_SOURCES_KEY,
    queryFn: () => listQuerySources(),
    enabled: !!id,
  });
  const item = query.data?.items.find(candidate => candidate.id === id) ?? null;
  if (id && (query.isPending || query.isError || !item)) {
    const denied = query.isError && query.error instanceof ApiError && query.error.status === 403;
    return <EntityEditorPage scope="routed"
      title={t(id ? "observability.source.editTitle" : "observability.source.createTitle")}
      onBack={() => { void navigate(observabilityListHref(QUERY_SOURCES_VIEW)); }}
      backLabel={t("back")} cancelLabel={t("cancel")}>
      <PageState kind={query.isPending ? "loading" : query.isError ? "error" : "empty"}
        title={denied ? t("accessDenied.title") : t(query.isPending ? "loading" : query.isError ? "observability.entityLoadFailed" : "observability.entityNotFound")}
        description={denied ? t("accessDenied.body") : undefined}
        action={query.isError && !denied ? <Button variant="outline" onClick={() => { void query.refetch(); }}>{t("retry")}</Button> : undefined} />
    </EntityEditorPage>;
  }

  return (
    <RequireCapability check={(p) => p.can(id ? "UPDATE" : "CREATE", "MONITORING", "entry")}>
      <QuerySourceForm key={id ?? "new"} item={item} />
    </RequireCapability>
  );
};

export default QuerySourceEditor;
