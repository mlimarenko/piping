import { useState } from "react";
import { useTranslation } from "react-i18next";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Button } from "@/shared/ui-primitives/button";
import FormSelect from "@/shared/ui-shared/FormSelect";
import PageState from "@/shared/ui-shared/PageState";
import { listQuerySources } from "../api";
import { QUERY_SOURCES_KEY } from "../keys";
import { getCatalog, refreshCatalog, supportsProvisioning } from "./api";
import { ProvisioningWorkflow } from "./ProvisioningWorkflow";

export default function ProvisioningScreen({ initialSourceId = "" }: { initialSourceId?: string }) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const canUpdate = can("UPDATE", "MONITORING", "entry");
  const [sourceId, setSourceId] = useState(initialSourceId);
  const queryClient = useQueryClient();
  const sources = useQuery({
    queryKey: QUERY_SOURCES_KEY,
    queryFn: () => listQuerySources(),
  });
  const zabbixSources = (sources.data?.items ?? []).filter((source) => source.source_type === "zabbix");
  const catalog = useQuery({
    queryKey: ["provisioning", "catalog", sourceId],
    queryFn: () => getCatalog(sourceId),
    enabled: !!sourceId,
  });
  const refresh = useMutation({
    mutationFn: refreshCatalog,
    onSuccess: (data, id) => queryClient.setQueryData(["provisioning", "catalog", id], data),
  });
  const errorText = (error: unknown) =>
    error instanceof ApiError && error.status === 403
      ? t("observability.provisioning.forbidden")
      : t("observability.provisioning.loadError");

  if (sources.isPending) return <PageState kind="loading" />;
  if (sources.isError) {
    return (
      <PageState
        kind="error"
        title={errorText(sources.error)}
        action={<Button variant="outline" onClick={() => void sources.refetch()}>{t("observability.provisioning.retry")}</Button>}
      />
    );
  }
  if (!zabbixSources.length) {
    return (
      <PageState
        kind="empty"
        title={t("observability.provisioning.noSources")}
        description={t("observability.provisioning.noSourcesHint")}
      />
    );
  }

  return (
    <section className="flex min-w-0 flex-col gap-6">
      <header className="space-y-2">
        <h2 className="text-lg font-semibold">{t("observability.provisioning.title")}</h2>
        <p className="text-sm text-muted-foreground">{t("observability.provisioning.introduction")}</p>
      </header>
      <div className="max-w-lg space-y-2">
        <FormSelect
          label={t("observability.provisioning.source")}
          value={sourceId}
          onValueChange={setSourceId}
          placeholder={t("observability.provisioning.selectSource")}
          options={zabbixSources.map((source) => ({
            value: source.id,
            label: `${source.name} (${source.slug})`,
          }))}
          help={t("observability.provisioning.credentials")}
        />
      </div>
      {sourceId && (
        <section className="space-y-3 border-t pt-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="font-semibold">{t("observability.provisioning.catalog")}</h3>
            {canUpdate && (
              <Button
                variant="outline"
                disabled={refresh.isPending}
                onClick={() => refresh.mutate(sourceId)}
              >
                {t("observability.provisioning.refresh")}
              </Button>
            )}
          </div>
          {refresh.isError && <PageState kind="error" title={errorText(refresh.error)} />}
          {catalog.isPending ? (
            <PageState kind="loading" />
          ) : catalog.isError ? (
            <PageState
              kind="error"
              title={errorText(catalog.error)}
              action={<Button variant="outline" onClick={() => void catalog.refetch()}>{t("observability.provisioning.retry")}</Button>}
            />
          ) : (
            <>
              <p className="text-sm">
                {t("observability.provisioning.version")}: {catalog.data.api_version} · {t("observability.provisioning.fetched")}: {catalog.data.fetched_at ?? t("observability.provisioning.notFetched")}
              </p>
              {!supportsProvisioning(catalog.data.api_version) && (
                <p role="alert" className="text-sm text-destructive">
                  {t("observability.provisioning.unsupported")}
                </p>
              )}
              <dl className="grid gap-3 min-[720px]:grid-cols-2">
                {([
                  ["observability.provisioning.catalogGroups", catalog.data.groups],
                  ["observability.provisioning.catalogTemplates", catalog.data.templates],
                  ["observability.provisioning.proxies", catalog.data.proxies],
                  ["observability.provisioning.proxyGroups", catalog.data.proxy_groups],
                ] as const).map(([label, entries]) => (
                  <div key={label}>
                    <dt className="text-sm font-medium">{t(label)}</dt>
                    <dd className="break-words text-sm text-muted-foreground">
                      {entries.map((entry) => entry.name).join(", ") || t("observability.provisioning.none")}
                    </dd>
                  </div>
                ))}
              </dl>
            </>
          )}
        </section>
      )}
      {sourceId && <ProvisioningWorkflow key={sourceId} sourceId={sourceId} catalog={catalog.data} />}
    </section>
  );
}
