import { useQuery } from "@tanstack/react-query";
import { Plug } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Link, useLocation, useParams } from "react-router";
import { ApiError } from "@/shared/api/client";
import type { SyncProvider } from "@/shared/api/types";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Button } from "@/shared/ui-primitives/button";
import DefinitionGrid from "@/shared/ui-shared/DefinitionGrid";
import EntityDetail from "@/shared/ui-shared/EntityDetail";
import { InspectorCopyButton } from "@/shared/ui-shared/InspectorAction";
import PageState from "@/shared/ui-shared/PageState";
import SectionLinks from "@/shared/ui-shared/SectionLinks";
import StatusChip from "@/shared/ui-shared/StatusChip";
import SurfaceCard, { SurfaceCardContent } from "@/shared/ui-shared/SurfaceCard";
import { getProvider, isCanonicalNotFound } from "./sync-api";
import SyncConnectionCheck from "./SyncConnectionCheck";
import SyncMappingList from "./SyncMappingList";
import SyncSourceDiscrepancies from "./SyncSourceDiscrepancies";
import SyncSourceRuns, { latestSyncJobQuery, SyncRunCensusValue, SyncRunCoverageValue, SyncRunStatus } from "./SyncSourceRuns";
import {
  isSyncId, syncProviderQueryKey, syncSourceDetailHref, syncSourceListHref,
  syncSourceRunHref, SYNC_SOURCE_SECTIONS, type SyncSourceSection,
} from "./syncSections";

function SyncSourceOverview({ provider }: Readonly<{ provider: SyncProvider }>) {
  const { t } = useTranslation();
  const location = useLocation();
  const { can, scopeKey } = usePermissions();
  const latest = useQuery(latestSyncJobQuery(provider.id, scopeKey));
  const status = latest.error instanceof ApiError ? latest.error.status : undefined;
  const forbidden = status === 401 || status === 403;
  const job = forbidden || status === 404 ? undefined : latest.data;
  const runHref = (id: string) => syncSourceRunHref(provider.id, id, location);
  const unknown = t("inventory.sync.sourceDetail.unknown");
  const idLabel = t("inventory.sync.sourceDetail.sourceId");
  const fields = [
    { label: t("inventory.sync.providerType"), value: provider.providerId === "netbox" ? "NetBox"
      : provider.providerId === "custom" ? t("inventory.sync.sourceDetail.customType") : unknown },
    { label: t("inventory.sync.sourceDetail.enabledLabel"), value: (
      <StatusChip status={provider.enabled ? "positive" : "neutral"} label={t(provider.enabled ? "enabled" : "disabled")} />
    ) },
    { label: idLabel, value: (
      <span className="group/inspector-row inline-flex min-w-0 items-center gap-1">
        <span className="min-w-0 break-all font-mono text-xs text-muted-foreground">{provider.id}</span>
        <InspectorCopyButton label={idLabel} value={provider.id} />
      </span>
    ) },
    { label: t("inventory.sync.sourceDetail.reachability"), value: (
      <SyncConnectionCheck key={`${provider.id}:${scopeKey}`} providerId={provider.id} canExecute={can("EXECUTE", "INVENTORY")} />
    ) },
    { label: t("inventory.sync.runCensus"), value: (
      <SyncRunCensusValue census={latest.isSuccess ? job?.census : undefined} runHref={runHref} showArea />
    ) },
    { label: t("inventory.sync.latestJob"), value: job ? (
      <Button variant="link" asChild className="h-auto p-0">
        <Link to={runHref(job.id)}><SyncRunStatus status={job.status} /></Link>
      </Button>
    ) : latest.isPending ? t("loading") : forbidden ? t("inventory.sync.sourceDetail.readForbidden")
      : latest.isError ? t("inventory.sync.latestJobLoadFailed") : t("inventory.sync.latestJobNone") },
    { label: t("inventory.sync.sourceDetail.latestCoverage"), value: <SyncRunCoverageValue coverage={job?.coverage} /> },
  ];

  return (
    <SurfaceCard>
      <SurfaceCardContent className="flex flex-col gap-4">
        <DefinitionGrid fields={fields} />
        {!forbidden && !latest.isPending && <div className="flex flex-wrap items-center gap-2">
          {latest.isError && job && <p role="status" className="text-sm text-muted-foreground">{t("inventory.sync.sourceDetail.staleRun")}</p>}
          <Button size="sm" variant="outline" onClick={() => void latest.refetch()} disabled={latest.isFetching}>
            {t(latest.isError ? "retry" : "inventory.sync.sourceDetail.refreshRun")}
          </Button>
        </div>}
      </SurfaceCardContent>
    </SurfaceCard>
  );
}

export default function SyncSourceDetail({ section }: Readonly<{ section: SyncSourceSection }>) {
  const { t } = useTranslation();
  const location = useLocation();
  const { providerId = "", runId } = useParams<{ providerId: string; runId?: string }>();
  const { scopeKey } = usePermissions();
  const valid = isSyncId(providerId);
  const providerQuery = useQuery({
    queryKey: syncProviderQueryKey(providerId, scopeKey),
    queryFn: () => getProvider(providerId),
    enabled: valid,
    retry: false,
    staleTime: 0,
  });
  const provider = providerQuery.isSuccess ? providerQuery.data : undefined;
  const status = providerQuery.error instanceof ApiError ? providerQuery.error.status : undefined;
  const missing = !valid || isCanonicalNotFound(providerQuery.error);
  const forbidden = status === 401 || status === 403;
  const providerHref = (next: SyncSourceSection) => syncSourceDetailHref(provider?.id ?? providerId, next, location);
  const body = !provider ? (
    valid && providerQuery.isPending
      ? <PageState kind="loading" />
      : <PageState kind="error"
          title={t(missing ? "inventory.sync.sourceDetail.notFound"
            : forbidden ? "inventory.sync.sourceDetail.readForbidden" : "inventory.sync.sourceDetail.loadFailed")}
          action={missing || forbidden ? undefined : (
            <Button variant="outline" onClick={() => void providerQuery.refetch()}>{t("retry")}</Button>
          )} />
  ) : section === "rules" ? (
    <SyncMappingList key={provider.id} providerId={provider.id} />
  ) : section === "runs" ? (
    <SyncSourceRuns
      providerId={provider.id}
      runId={runId}
      runsHref={providerHref("runs")}
      runHref={(id) => syncSourceRunHref(provider.id, id, location)}
    />
  ) : section === "discrepancies" ? (
    <SyncSourceDiscrepancies key={provider.id} providerId={provider.id} />
  ) : <SyncSourceOverview key={provider.id} provider={provider} />;

  return (
    <EntityDetail
      icon={Plug}
      title={provider?.name ?? t("inventory.sync.sourceDetail.title")}
      backHref={syncSourceListHref(valid ? providerId : null, location)}
      backLabel={t("inventory.sync.providersTab")}
      fields={[]}
      actions={[]}
      navigation={provider && (
        <SectionLinks
          label={t("inventory.sync.sourceDetail.sections")}
          activeValue={section}
          items={SYNC_SOURCE_SECTIONS.map(({ value, labelKey }) => ({
            value,
            label: t(labelKey),
            to: value === "runs" && section === "runs" && runId
              ? syncSourceRunHref(provider.id, runId, location)
              : providerHref(value),
          }))}
        />
      )}
      section={body}
    />
  );
}
